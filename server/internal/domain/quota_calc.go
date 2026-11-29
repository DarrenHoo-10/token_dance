package domain

import (
	"math"
)

const (
	// Minimum elapsed window (2 minutes) before trusting a linear burn-rate estimate.
	minQuotaBurnElapsedMs int64 = 2 * 60 * 1000
	// Minimum delta (0.2 percentage points) to consider active burn rather than idle noise.
	minQuotaBurnDeltaPct = 0.2
	// Maximum baseline age (6 hours) before rolling the baseline forward.
	maxQuotaBaselineAgeMs int64 = 6 * 60 * 60 * 1000
)

// EnrichQuotaWindows updates linear burn-rate projections (burnRatePerHour, pace,
// projectedExhaustAt) using prior baseline readings and returns the updated baseline map.
func EnrichQuotaWindows(
	windows []QuotaWindow,
	observedAtMs int64,
	priorBaseline map[string]QuotaBaselineEntry,
) ([]QuotaWindow, map[string]QuotaBaselineEntry) {
	nextBaseline := make(map[string]QuotaBaselineEntry, len(windows))
	enriched := make([]QuotaWindow, 0, len(windows))

	for _, w := range windows {
		win := w
		key := win.WindowKey
		if key == "" {
			if win.Label != "" {
				key = win.Label
			} else {
				key = "default"
			}
			win.WindowKey = key
		}
		if win.UsedPercent < 0 {
			win.UsedPercent = 0
		}
		if win.UsedPercent > 100 {
			win.UsedPercent = 100
		}

		// Preserve an existing baseline inside the same reset cycle if still valid;
		// otherwise start a new baseline at the current reading.
		base, hasBase := priorBaseline[key]
		sameCycle := hasBase && sameQuotaCycle(base.ResetsAt, win.ResetsAt) &&
			observedAtMs >= base.ObservedAt &&
			win.UsedPercent >= base.UsedPercent &&
			(observedAtMs-base.ObservedAt) <= maxQuotaBaselineAgeMs

		if !sameCycle {
			base = QuotaBaselineEntry{
				ResetsAt:    win.ResetsAt,
				ObservedAt:  observedAtMs,
				UsedPercent: win.UsedPercent,
			}
		}
		nextBaseline[key] = base

		if win.UsedPercent >= 100 {
			pace := QuotaPaceExhaust
			zero := 0.0
			exhaustAt := observedAtMs
			win.Pace = &pace
			win.BurnRatePerHour = &zero
			win.ProjectedExhaustAt = &exhaustAt
			enriched = append(enriched, win)
			continue
		}

		elapsedMs := observedAtMs - base.ObservedAt
		deltaPct := win.UsedPercent - base.UsedPercent
		if !sameCycle || elapsedMs < minQuotaBurnElapsedMs || deltaPct < minQuotaBurnDeltaPct {
			pace := QuotaPaceIdle
			win.Pace = &pace
			win.BurnRatePerHour = nil
			win.ProjectedExhaustAt = nil
			enriched = append(enriched, win)
			continue
		}

		hours := float64(elapsedMs) / 3600000.0
		ratePerHour := math.Round((deltaPct/hours)*100.0) / 100.0
		win.BurnRatePerHour = &ratePerHour

		remainingPct := 100.0 - win.UsedPercent
		hoursToExhaust := remainingPct / ratePerHour
		projectedMs := observedAtMs + int64(math.Round(hoursToExhaust*3600000.0))
		win.ProjectedExhaustAt = &projectedMs

		pace := QuotaPaceOK
		if win.ResetsAt != nil {
			resetsAtMs := normalizeTimestampMs(*win.ResetsAt)
			if resetsAtMs > observedAtMs {
				if projectedMs <= resetsAtMs {
					pace = QuotaPaceExhaust
				} else {
					remainingCycleMs := float64(resetsAtMs - observedAtMs)
					projectedAtReset := win.UsedPercent + ratePerHour*(remainingCycleMs/3600000.0)
					if projectedAtReset >= 85.0 {
						pace = QuotaPaceTight
					}
				}
			}
		} else if win.UsedPercent >= 80.0 {
			pace = QuotaPaceTight
		}
		win.Pace = &pace
		enriched = append(enriched, win)
	}

	return enriched, nextBaseline
}

func sameQuotaCycle(a, b *int64) bool {
	if a == nil && b == nil {
		return true
	}
	if a == nil || b == nil {
		return false
	}
	diff := normalizeTimestampMs(*a) - normalizeTimestampMs(*b)
	if diff < 0 {
		diff = -diff
	}
	// Tolerate small clock/rounding jitter (<= 2 minutes) on resetsAt.
	return diff <= 2*60*1000
}

func normalizeTimestampMs(ts int64) int64 {
	// Support both Unix seconds (10 digits) and Unix milliseconds (13 digits).
	if ts > 0 && ts < 100_000_000_000 {
		return ts * 1000
	}
	return ts
}
