package worker

import (
	"testing"

	v2 "tokendance/internal/protocol/v2"
)

func TestAccumulateUsage_PairedTPS(t *testing.T) {
	u := func(s string) *v2.UInt64String {
		v := v2.UInt64String(s)
		return &v
	}

	t.Run("paired output_tokens and duration_ms accumulate TPS numerator and denominator", func(t *testing.T) {
		payload := &v2.EventPayload{
			Meta: &v2.MetaPayload{Accuracy: v2.AccuracyExact},
			Usage: &v2.UsagePayload{
				InputContextTokens: u("1000"),
				OutputTokens:       u("250"),
				CacheReadTokens:    u("600"),
			},
			Activity: &v2.ActivityPayload{
				DurationMs: u("5000"),
			},
		}
		delta := map[string]int64{}
		if err := accumulateUsage(payload, delta); err != nil {
			t.Fatalf("accumulateUsage failed: %v", err)
		}
		if got := delta["tps_eligible_output_tokens"]; got != 250 {
			t.Fatalf("tps_eligible_output_tokens=%d, want 250", got)
		}
		if got := delta["tps_eligible_duration_ms"]; got != 5000 {
			t.Fatalf("tps_eligible_duration_ms=%d, want 5000", got)
		}
		if got := delta["tps_pair_known_count"]; got != 1 {
			t.Fatalf("tps_pair_known_count=%d, want 1", got)
		}
		if got := delta["cache_eligible_input_tokens"]; got != 1000 {
			t.Fatalf("cache_eligible_input_tokens=%d, want 1000", got)
		}
		if got := delta["cache_eligible_read_tokens"]; got != 600 {
			t.Fatalf("cache_eligible_read_tokens=%d, want 600", got)
		}
	})

	t.Run("missing or zero duration_ms does not pollute TPS denominator or numerator", func(t *testing.T) {
		for _, dur := range []*v2.UInt64String{nil, u("0")} {
			payload := &v2.EventPayload{
				Meta: &v2.MetaPayload{Accuracy: v2.AccuracyExact},
				Usage: &v2.UsagePayload{
					InputContextTokens: u("500"),
					OutputTokens:       u("120"),
				},
				Activity: &v2.ActivityPayload{DurationMs: dur},
			}
			delta := map[string]int64{}
			if err := accumulateUsage(payload, delta); err != nil {
				t.Fatalf("accumulateUsage failed: %v", err)
			}
			if delta["tps_eligible_output_tokens"] != 0 || delta["tps_eligible_duration_ms"] != 0 || delta["tps_pair_known_count"] != 0 {
				t.Fatalf("expected zero TPS delta when duration=%v, got %+v", dur, delta)
			}
		}
	})
}
