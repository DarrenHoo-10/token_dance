package httpapi

import (
	"bytes"
	"crypto/ed25519"
	"crypto/rand"
	stdsha256 "crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"testing"
	"time"

	"tokendance/internal/analytics"
	"tokendance/internal/auth"
	"tokendance/internal/clock"
	"tokendance/internal/config"
	"tokendance/internal/device"
	"tokendance/internal/domain"
	"tokendance/internal/export"
	"tokendance/internal/leaderboard"
	"tokendance/internal/media"
	"tokendance/internal/privacy"
	"tokendance/internal/profile"
	"tokendance/internal/provider"
	"tokendance/internal/search"
	"tokendance/internal/store/memory"
)

func TestQuotaBurnRateCalculation(t *testing.T) {
	now := int64(1_795_800_000_000)
	resetAt := now + 4*3600*1000
	w1 := []domain.QuotaWindow{{
		WindowKey:     "codex:five_hour",
		Label:         "five_hour",
		WindowMinutes: 300,
		UsedPercent:   20.0,
		ResetsAt:      &resetAt,
	}}
	enriched1, base1 := domain.EnrichQuotaWindows(w1, now, nil)
	if len(enriched1) != 1 || enriched1[0].Pace == nil || *enriched1[0].Pace != domain.QuotaPaceIdle {
		t.Fatalf("expected initial reading to be idle, got %+v", enriched1)
	}

	// 30 minutes later, usage rose from 20% to 45% => 50%/hr => remaining 55% exhausts in 1.1h < 3.5h reset => exhaust.
	later := now + 30*60*1000
	w2 := []domain.QuotaWindow{{
		WindowKey:     "codex:five_hour",
		Label:         "five_hour",
		WindowMinutes: 300,
		UsedPercent:   45.0,
		ResetsAt:      &resetAt,
	}}
	enriched2, _ := domain.EnrichQuotaWindows(w2, later, base1)
	if enriched2[0].BurnRatePerHour == nil || *enriched2[0].BurnRatePerHour != 50.0 {
		t.Fatalf("expected burnRatePerHour=50.0, got %+v", enriched2[0].BurnRatePerHour)
	}
	if enriched2[0].Pace == nil || *enriched2[0].Pace != domain.QuotaPaceExhaust {
		t.Fatalf("expected pace=exhaust, got %+v", enriched2[0].Pace)
	}
	if enriched2[0].ProjectedExhaustAt == nil || *enriched2[0].ProjectedExhaustAt >= resetAt {
		t.Fatalf("expected projectedExhaustAt before reset, got %+v", enriched2[0].ProjectedExhaustAt)
	}
}

func TestNexInternalBootstrapAndQuotaRoundTrip(t *testing.T) {
	cfg := config.DefaultConfig()
	cfg.NexInternalSecret = "test-nex-internal-secret-at-least-32-bytes"
	st := memory.NewMemoryStore()
	clk := clock.RealClock{}
	storage, _ := provider.NewObjectStorage(cfg)

	authSvc := auth.NewService(st, cfg, clk)
	router := NewRouter(
		authSvc,
		profile.NewService(st, clk),
		privacy.NewService(st, clk),
		analytics.NewServiceWithConfig(st, cfg, clk),
		device.NewService(st, cfg, clk),
		export.NewServiceWithConfig(st, cfg, clk, storage),
		media.NewService(st, cfg, clk, storage),
		search.NewService(st, clk),
		leaderboard.NewService(st),
	)

	signNex := func(method, target, nexUserID string, body []byte) *http.Request {
		req := httptest.NewRequest(method, target, bytes.NewReader(body))
		ts := time.Now().UTC().Format(time.RFC3339Nano)
		hash := stdsha256.Sum256(body)
		sig := ComputeNexInternalSignature(cfg.NexInternalSecret, method, target, ts, nexUserID, hex.EncodeToString(hash[:]))
		req.Header.Set("Content-Type", "application/json")
		req.Header.Set("X-Nex-User-Id", nexUserID)
		req.Header.Set("X-Nex-Display-Name", "Alice Nex")
		req.Header.Set("X-Nex-Timestamp", ts)
		req.Header.Set("X-Nex-Signature", sig)
		return req
	}

	// 1. Missing signature must fail 401.
	badRec := httptest.NewRecorder()
	router.ServeHTTP(badRec, httptest.NewRequest(http.MethodGet, "/api/internal/nex/summary", nil))
	if badRec.Code != http.StatusUnauthorized {
		t.Fatalf("expected 401 without S2S auth, got %d", badRec.Code)
	}

	// 2. Collector bootstrap JIT-provisions user and returns session + grant tokens.
	bootBody := []byte(`{"deviceLabel":"Alice Laptop"}`)
	bootRec := httptest.NewRecorder()
	router.ServeHTTP(bootRec, signNex(http.MethodPost, "/api/internal/nex/collector-bootstrap", "nex_u_001", bootBody))
	if bootRec.Code != http.StatusOK {
		t.Fatalf("expected 200 on bootstrap, got %d: %s", bootRec.Code, bootRec.Body.String())
	}
	var boot domain.NexCollectorBootstrapResult
	if err := json.Unmarshal(bootRec.Body.Bytes(), &boot); err != nil {
		t.Fatalf("decode bootstrap: %v", err)
	}
	if boot.UserID == "" || boot.SessionToken == "" || boot.GrantToken == "" {
		t.Fatalf("incomplete bootstrap response: %+v", boot)
	}

	// 3. Register a Linux installation using the minted grant token.
	pub, priv, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	regPayload, _ := json.Marshal(map[string]interface{}{
		"publicKey":        hex.EncodeToString(pub),
		"deviceName":       "Alice Linux Box",
		"osType":           "linux",
		"architecture":     "x86_64",
		"collectorVersion": "0.2.0",
	})
	regReq := httptest.NewRequest(http.MethodPost, "/v1/installations/register", bytes.NewReader(regPayload))
	regReq.Header.Set("Content-Type", "application/json")
	regReq.Header.Set("Authorization", "Bearer "+boot.GrantToken)
	regRec := httptest.NewRecorder()
	router.ServeHTTP(regRec, regReq)
	if regRec.Code != http.StatusOK {
		t.Fatalf("expected 200 on linux register, got %d: %s", regRec.Code, regRec.Body.String())
	}
	var regResp struct {
		InstallationID string `json:"installationId"`
	}
	_ = json.Unmarshal(regRec.Body.Bytes(), &regResp)

	// 4. Upload signed quota snapshot to /v2/telemetry/quotas.
	resetAt := time.Now().UTC().Add(3 * time.Hour).UnixMilli()
	quotaBody, _ := json.Marshal(domain.QuotaUploadRequest{
		ProtocolVersion: 2,
		RequestID:       "req_quota_1",
		Quotas: []domain.QuotaUploadItem{{
			HarnessID:  "codex",
			Status:     "ready",
			ObservedAt: time.Now().UTC().UnixMilli(),
			Windows: []domain.QuotaWindow{{
				WindowKey:     "codex:five_hour",
				Label:         "five_hour",
				WindowMinutes: 300,
				UsedPercent:   34.5,
				ResetsAt:      &resetAt,
			}},
		}},
	})
	ts := time.Now().UTC().Format(time.RFC3339Nano)
	nonce := "quota-nonce-1234567890"
	bodyHash := stdsha256.Sum256(quotaBody)
	bodyHashHex := hex.EncodeToString(bodyHash[:])
	canonical := telemetryCanonicalRequestV2(http.MethodPost, "/v2/telemetry/quotas", ts, nonce, bodyHashHex, regResp.InstallationID, "1")
	sig := base64.RawURLEncoding.EncodeToString(ed25519.Sign(priv, []byte(canonical)))

	qReq := httptest.NewRequest(http.MethodPost, "/v2/telemetry/quotas", bytes.NewReader(quotaBody))
	qReq.Header.Set("Content-Type", "application/json")
	qReq.Header.Set("Authorization", "Bearer "+boot.SessionToken)
	qReq.Header.Set("X-Device-Authorization", "Device "+regResp.InstallationID+":"+sig)
	qReq.Header.Set("X-Timestamp", ts)
	qReq.Header.Set("X-Nonce", nonce)
	qReq.Header.Set("X-Body-SHA256", bodyHashHex)
	qReq.Header.Set("X-Binding-Status-Version", "1")
	qRec := httptest.NewRecorder()
	router.ServeHTTP(qRec, qReq)
	if qRec.Code != http.StatusOK {
		t.Fatalf("expected 200 on quota upload, got %d: %s", qRec.Code, qRec.Body.String())
	}

	// 5. Query quotas via internal S2S endpoint filtered by installationId.
	listRec := httptest.NewRecorder()
	router.ServeHTTP(listRec, signNex(http.MethodGet, "/api/internal/nex/quotas?installationId="+regResp.InstallationID, "nex_u_001", nil))
	if listRec.Code != http.StatusOK {
		t.Fatalf("expected 200 on internal quotas, got %d: %s", listRec.Code, listRec.Body.String())
	}
	var quotasResp domain.UserQuotasResponse
	if err := json.Unmarshal(listRec.Body.Bytes(), &quotasResp); err != nil {
		t.Fatalf("decode quotas response: %v", err)
	}
	if len(quotasResp.Devices) != 1 || len(quotasResp.Devices[0].Quotas) != 1 || quotasResp.Devices[0].Quotas[0].HarnessID != "codex" {
		t.Fatalf("unexpected quotas response: %+v", quotasResp)
	}

	// 6. Verify hourly distribution & summary via internal S2S endpoint.
	sumRec := httptest.NewRecorder()
	router.ServeHTTP(sumRec, signNex(http.MethodGet, "/api/internal/nex/summary?range=30d&installationId="+regResp.InstallationID, "nex_u_001", nil))
	if sumRec.Code != http.StatusOK {
		t.Fatalf("expected 200 on internal summary, got %d: %s", sumRec.Code, sumRec.Body.String())
	}
	hrRec := httptest.NewRecorder()
	router.ServeHTTP(hrRec, signNex(http.MethodGet, "/api/internal/nex/hourly-distribution?range=30d&tzOffsetMinutes=480", "nex_u_001", nil))
	if hrRec.Code != http.StatusOK {
		t.Fatalf("expected 200 on internal hourly-distribution, got %d: %s", hrRec.Code, hrRec.Body.String())
	}
}
