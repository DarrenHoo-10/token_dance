package domain

import (
	"encoding/json"
	"math"
	"testing"
)

func TestEligibleStreamingTPS(t *testing.T) {
	if _, ok := EligibleStreamingTPS(15, 1000); ok {
		t.Fatal("expected <16 output tokens to be excluded")
	}
	if _, ok := EligibleStreamingTPS(100, 299); ok {
		t.Fatal("expected <300ms decode duration to be excluded")
	}
	if _, ok := EligibleStreamingTPS(1000, 1000); ok {
		t.Fatal("expected 1000 tok/s outlier (>600) to be excluded")
	}
	if _, ok := EligibleStreamingTPS(20, 60_000); ok {
		t.Fatal("expected 0.33 tok/s outlier (<0.5) to be excluded")
	}
	tps, ok := EligibleStreamingTPS(120, 2000)
	if !ok || math.Abs(tps-60.0) > 1e-6 {
		t.Fatalf("expected 60.0 tok/s, got %v (ok=%v)", tps, ok)
	}
}

func TestTPSDistributionQuantilesAndMerge(t *testing.T) {
	var dist TPSDistribution
	ttft := uint64(820)
	// 95 samples around 50 tok/s, 4 samples around 80 tok/s, 1 tail spike at 220 tok/s.
	for i := 0; i < 95; i++ {
		dist.Merge(NewSingleTPSDistribution(50.0, &ttft), 1)
	}
	for i := 0; i < 4; i++ {
		dist.Merge(NewSingleTPSDistribution(80.0, nil), 1)
	}
	dist.Merge(NewSingleTPSDistribution(220.0, nil), 1)

	if dist.Count != 100 {
		t.Fatalf("expected count=100, got %d", dist.Count)
	}
	if dist.TTFTCount != 95 {
		t.Fatalf("expected ttftCount=95, got %d", dist.TTFTCount)
	}
	p50, ok := dist.Quantile(0.50)
	if !ok || p50 < 48 || p50 > 52 {
		t.Fatalf("expected P50 near 50, got %v (ok=%v)", p50, ok)
	}
	mean, ok := dist.Mean()
	if !ok || math.Abs(mean-52.9) > 0.2 {
		t.Fatalf("expected Mean near 52.9, got %v (ok=%v)", mean, ok)
	}
	p99, ok := dist.Quantile(0.99)
	if !ok || p99 < 80 || p99 > 230 {
		t.Fatalf("expected P99 in upper tail, got %v (ok=%v)", p99, ok)
	}

	// JSON round-trip and negative reversal must leave empty distribution.
	raw, err := json.Marshal(&dist)
	if err != nil {
		t.Fatalf("marshal failed: %v", err)
	}
	parsed := ParseTPSDistribution(raw)
	if parsed == nil || parsed.Count != 100 {
		t.Fatalf("expected parsed count=100, got %#v", parsed)
	}
	var merged TPSDistribution
	merged.Merge(parsed, 1)
	merged.Merge(&dist, -1)
	if !merged.IsEmpty() {
		t.Fatalf("expected reversed distribution to be empty, got %#v", merged)
	}
	if _, ok := merged.Quantile(0.50); ok {
		t.Fatal("expected empty distribution quantile to return ok=false")
	}
}
