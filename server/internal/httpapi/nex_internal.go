package httpapi

import (
	"bytes"
	"context"
	"crypto/ed25519"
	"crypto/hmac"
	stdsha256 "crypto/sha256"
	"crypto/subtle"
	"encoding/hex"
	"io"
	"net/http"
	"strconv"
	"strings"
	"time"

	"tokendance/internal/domain"
	v2 "tokendance/internal/protocol/v2"
)

const (
	nexInternalClockSkew    = 5 * time.Minute
	maxNexInternalBodyBytes = 256 * 1024
	maxQuotaItemsPerUpload  = 32
)

// ComputeNexInternalSignature signs an S2S request from nex_bot Core to TokenDance.
func ComputeNexInternalSignature(secret, method, requestURI, timestamp, nexUserID, bodySHA256Hex string) string {
	canonical := strings.ToUpper(method) + "\n" + requestURI + "\n" + timestamp + "\n" + nexUserID + "\n" + strings.ToLower(bodySHA256Hex)
	mac := hmac.New(stdsha256.New, []byte(secret))
	_, _ = mac.Write([]byte(canonical))
	return hex.EncodeToString(mac.Sum(nil))
}

// RequireNexInternalAuth authenticates internal BFF requests from nex_bot Core
// via HMAC-SHA256 and resolves (or JIT-provisions) the mapped TokenDance user.
func (m *Middleware) RequireNexInternalAuth(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		cfg := m.authService.Config()
		if cfg == nil || strings.TrimSpace(cfg.NexInternalSecret) == "" {
			WriteError(w, r, domain.NewAppError(503, "NEX_INTERNAL_UNCONFIGURED", "api.unavailable", "nex internal integration is not configured", nil, nil))
			return
		}

		nexUserID := strings.TrimSpace(r.Header.Get("X-Nex-User-Id"))
		tsRaw := strings.TrimSpace(r.Header.Get("X-Nex-Timestamp"))
		sigRaw := strings.TrimSpace(r.Header.Get("X-Nex-Signature"))
		displayName := strings.TrimSpace(r.Header.Get("X-Nex-Display-Name"))
		if nexUserID == "" || tsRaw == "" || sigRaw == "" {
			WriteError(w, r, domain.NewAppError(401, "AUTH_REQUIRED", "auth.required", "missing nex internal authentication headers", nil, domain.ErrUnauthorized))
			return
		}

		ts, err := time.Parse(time.RFC3339Nano, tsRaw)
		if err != nil {
			WriteError(w, r, domain.NewAppError(401, "AUTH_INVALID_TIMESTAMP", "auth.invalidTimestamp", "invalid X-Nex-Timestamp", nil, domain.ErrUnauthorized))
			return
		}
		now := time.Now().UTC()
		if ts.Before(now.Add(-nexInternalClockSkew)) || ts.After(now.Add(nexInternalClockSkew)) {
			WriteError(w, r, domain.NewAppError(401, "AUTH_TIMESTAMP_EXPIRED", "auth.timestampExpired", "X-Nex-Timestamp outside allowed skew", nil, domain.ErrUnauthorized))
			return
		}

		var bodyBytes []byte
		if r.Body != nil {
			r.Body = http.MaxBytesReader(w, r.Body, maxNexInternalBodyBytes)
			bodyBytes, err = io.ReadAll(r.Body)
			if err != nil {
				WriteError(w, r, domain.NewAppError(400, "API_INVALID_ARGUMENT", "api.invalidBody", "failed to read request body", nil, err))
				return
			}
			r.Body = io.NopCloser(bytes.NewReader(bodyBytes))
		}

		bodyHash := stdsha256.Sum256(bodyBytes)
		expected := ComputeNexInternalSignature(cfg.NexInternalSecret, r.Method, r.URL.RequestURI(), tsRaw, nexUserID, hex.EncodeToString(bodyHash[:]))
		if subtle.ConstantTimeCompare([]byte(strings.ToLower(sigRaw)), []byte(expected)) != 1 {
			WriteError(w, r, domain.NewAppError(401, "AUTH_INVALID_SIGNATURE", "auth.invalidSignature", "invalid nex internal signature", nil, domain.ErrUnauthorized))
			return
		}

		user, err := m.authService.ResolveOrProvisionNexUser(r.Context(), nexUserID, displayName)
		if err != nil {
			WriteError(w, r, err)
			return
		}
		ctx := context.WithValue(r.Context(), UserContextKey, user)
		next.ServeHTTP(w, r.WithContext(ctx))
	})
}

type nexCollectorBootstrapReq struct {
	DeviceLabel string `json:"deviceLabel"`
}

// NexCollectorBootstrap mints a collector session + device registration grant
// for a standalone nex_bot device without requiring a separate TokenDance login.
func (h *Handlers) NexCollectorBootstrap(w http.ResponseWriter, r *http.Request) {
	user := GetUserFromContext(r.Context())
	if user == nil {
		WriteError(w, r, domain.NewAppError(401, "AUTH_REQUIRED", "auth.required", "authentication required", nil, domain.ErrUnauthorized))
		return
	}

	var req nexCollectorBootstrapReq
	if r.Body != nil && r.ContentLength != 0 {
		if err := decodeJSON(w, r, 64*1024, &req); err != nil && !strings.Contains(err.Error(), "EOF") {
			WriteError(w, r, err)
			return
		}
	}

	loginRes, err := h.auth.MintCollectorSession(r.Context(), user, req.DeviceLabel)
	if err != nil {
		WriteError(w, r, err)
		return
	}
	grant, err := h.device.CreateDeviceGrant(r.Context(), user.UserID, loginRes.Session.SessionID)
	if err != nil {
		WriteError(w, r, err)
		return
	}

	WriteJSON(w, http.StatusOK, domain.NexCollectorBootstrapResult{
		UserID:       user.UserID,
		SessionToken: loginRes.SessionToken,
		GrantToken:   grant.GrantToken,
		ExpiresAt:    loginRes.Session.AbsoluteExpiresAt,
	})
}

func (h *Handlers) GetHourlyDistribution(w http.ResponseWriter, r *http.Request) {
	user := GetUserFromContext(r.Context())
	tzOffset := 480
	if raw := strings.TrimSpace(r.URL.Query().Get("tzOffsetMinutes")); raw != "" {
		if parsed, err := strconv.Atoi(raw); err == nil && parsed >= -720 && parsed <= 840 {
			tzOffset = parsed
		}
	}
	filter := domain.AnalyticsFilter{
		AgentID:        queryFilterID(r, "agent"),
		ModelID:        queryFilterID(r, "model"),
		InstallationID: queryFilterID(r, "installationId"),
	}
	resp, err := h.analytics.GetHourlyDistribution(
		r.Context(), user.UserID,
		r.URL.Query().Get("range"), r.URL.Query().Get("from"), r.URL.Query().Get("to"),
		filter, tzOffset,
	)
	if err != nil {
		WriteError(w, r, err)
		return
	}
	WriteJSON(w, http.StatusOK, resp)
}

func (h *Handlers) GetUserQuotas(w http.ResponseWriter, r *http.Request) {
	user := GetUserFromContext(r.Context())
	resp, err := h.analytics.GetUserQuotas(r.Context(), user.UserID, queryFilterID(r, "installationId"))
	if err != nil {
		WriteError(w, r, err)
		return
	}
	WriteJSON(w, http.StatusOK, resp)
}

// IngestTelemetryQuotasV2 accepts device-signed quota snapshots from collectors.
func (h *Handlers) IngestTelemetryQuotasV2(w http.ResponseWriter, r *http.Request) {
	user := GetUserFromContext(r.Context())
	if user == nil {
		WriteError(w, r, domain.NewAppError(401, "AUTH_REQUIRED", "auth.required", "authentication required", nil, domain.ErrUnauthorized))
		return
	}
	if user.AccountStatus != domain.AccountStatusActive {
		WriteError(w, r, domain.NewAppError(403, "ACCOUNT_ACTION_NOT_ALLOWED", "auth.accountSuspended", "user account is not active", nil, domain.ErrAccountSuspended))
		return
	}

	installationID, signature, err := parseDeviceAuthorization(r.Header.Get("X-Device-Authorization"))
	if err != nil {
		WriteError(w, r, err)
		return
	}
	timestampValue := strings.TrimSpace(r.Header.Get("X-Timestamp"))
	nonce := strings.TrimSpace(r.Header.Get("X-Nonce"))
	bodyHashValue := strings.TrimSpace(r.Header.Get("X-Body-SHA256"))
	bindingVersionRaw := strings.TrimSpace(r.Header.Get("X-Binding-Status-Version"))
	bindingVersion, err := strconv.ParseUint(bindingVersionRaw, 10, 64)
	if err != nil || bindingVersion == 0 {
		WriteError(w, r, domain.NewAppError(400, "API_INVALID_ARGUMENT", "device.invalidBindingVersion", "X-Binding-Status-Version must be a positive integer", nil, domain.ErrInvalidArgument))
		return
	}

	if _, err := validateTelemetryHeaders(timestampValue, nonce, bodyHashValue, time.Now().UTC()); err != nil {
		WriteError(w, r, err)
		return
	}

	rawBody, body, err := readTelemetryV2Body(w, r)
	if err != nil {
		WriteError(w, r, err)
		return
	}
	requestHash := stdsha256.Sum256(rawBody)
	headerHash, err := hex.DecodeString(bodyHashValue)
	if err != nil || len(headerHash) != stdsha256.Size || subtle.ConstantTimeCompare(headerHash, requestHash[:]) != 1 {
		WriteError(w, r, domain.NewAppError(400, "INGEST_BODY_HASH_MISMATCH", "ingest.bodyHashMismatch", "X-Body-SHA256 does not match the transmitted request body", nil, domain.ErrInvalidArgument))
		return
	}

	inst, err := h.device.GetIngestInstallation(r.Context(), installationID)
	if err != nil {
		WriteError(w, r, err)
		return
	}
	canonical := telemetryCanonicalRequestV2(
		r.Method,
		r.URL.EscapedPath(),
		timestampValue,
		nonce,
		hex.EncodeToString(requestHash[:]),
		installationID,
		bindingVersionRaw,
	)
	if !ed25519.Verify(ed25519.PublicKey(inst.DevicePublicKey[:]), []byte(canonical), signature) {
		WriteError(w, r, domain.NewAppError(401, "DEVICE_SIGNATURE_INVALID", "device.invalidSignature", "invalid device request signature", nil, domain.ErrUnauthorized))
		return
	}

	var in domain.QuotaUploadRequest
	if err := decodeTelemetryJSON(body, &in); err != nil {
		WriteError(w, r, err)
		return
	}
	if in.ProtocolVersion != v2.ProtocolVersionNumber {
		WriteError(w, r, domain.NewAppError(400, "API_INVALID_ARGUMENT", "ingest.unsupportedProtocol", "protocolVersion must be 2", nil, domain.ErrInvalidArgument))
		return
	}
	if strings.TrimSpace(in.RequestID) == "" || len(in.Quotas) == 0 || len(in.Quotas) > maxQuotaItemsPerUpload {
		WriteError(w, r, domain.NewAppError(400, "API_INVALID_ARGUMENT", "ingest.invalidBatchSize", "quotas must contain between 1 and 32 items", nil, domain.ErrInvalidArgument))
		return
	}

	snaps, err := h.device.UpsertQuotaSnapshots(r.Context(), user.UserID, installationID, bindingVersion, in.Quotas)
	if err != nil {
		WriteError(w, r, err)
		return
	}

	WriteJSON(w, http.StatusOK, map[string]interface{}{
		"requestId":    in.RequestID,
		"serverTimeMs": strconv.FormatInt(time.Now().UTC().UnixMilli(), 10),
		"updated":      len(snaps),
		"quotas":       snaps,
	})
}
