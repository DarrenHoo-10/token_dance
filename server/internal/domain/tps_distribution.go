package domain

import (
	"encoding/json"
	"math"
	"strconv"
)

const (
	// Minimum output tokens & decode duration for a streaming request to count
	// toward TPS distribution statistics (filters out 1-word bursts & noise).
	TPSMinEligibleOutputTokens uint64 = 16
	TPSMinEligibleDurationMs   uint64 = 300
	TPSMaxEligibleDurationMs   uint64 = 3_600_000
	TPSMinPlausibleValue              = 0.5
	TPSMaxPlausibleValue              = 600.0
	TPSHistogramBinCount              = 60
)

// TPSDistribution stores an additive, mergeable 60-bin speed histogram and
// equal-weight sample sum so any combination of time buckets, devices, and
// models can compute Mean, Median (P50), and P99 without scanning raw events.
type TPSDistribution struct {
	Bins      map[string]int64 `json:"bins,omitempty"`
	SumX10    int64            `json:"sumX10"`
	Count     int64            `json:"count"`
	TTFTSumMs int64            `json:"ttftSumMs,omitempty"`
	TTFTCount int64            `json:"ttftCount,omitempty"`
}

// EligibleStreamingTPS validates a paired (outputTokens, durationMs) sample
// and returns its tokens-per-second rate when within plausible streaming bounds.
func EligibleStreamingTPS(outputTokens, durationMs uint64) (float64, bool) {
	if outputTokens < TPSMinEligibleOutputTokens ||
		durationMs < TPSMinEligibleDurationMs ||
		durationMs > TPSMaxEligibleDurationMs {
		return 0, false
	}
	tps := float64(outputTokens) / (float64(durationMs) / 1000.0)
	if math.IsNaN(tps) || math.IsInf(tps, 0) || tps < TPSMinPlausibleValue || tps > TPSMaxPlausibleValue {
		return 0, false
	}
	return tps, true
}

// TPSBinIndex maps a positive tok/s value into one of 60 fixed bins:
//   0..19:  [0, 40)   step 2 tok/s
//   20..39: [40, 120) step 4 tok/s
//   40..54: [120, 270) step 10 tok/s
//   55..59: [270,300), [300,350), [350,400), [400,500), [500,600]
func TPSBinIndex(tps float64) int {
	if tps <= 0 {
		return 0
	}
	if tps < 40 {
		return int(tps / 2.0)
	}
	if tps < 120 {
		return 20 + int((tps-40.0)/4.0)
	}
	if tps < 270 {
		return 40 + int((tps-120.0)/10.0)
	}
	if tps < 300 {
		return 55
	}
	if tps < 350 {
		return 56
	}
	if tps < 400 {
		return 57
	}
	if tps < 500 {
		return 58
	}
	return 59
}

// TPSBinBounds returns the [lo, hi] tok/s interval for a histogram bin index.
func TPSBinBounds(bin int) (float64, float64) {
	switch {
	case bin <= 0:
		return 0, 2
	case bin < 20:
		lo := float64(bin * 2)
		return lo, lo + 2
	case bin < 40:
		lo := 40.0 + float64((bin-20)*4)
		return lo, lo + 4
	case bin < 55:
		lo := 120.0 + float64((bin-40)*10)
		return lo, lo + 10
	case bin == 55:
		return 270, 300
	case bin == 56:
		return 300, 350
	case bin == 57:
		return 350, 400
	case bin == 58:
		return 400, 500
	default:
		return 500, 600
	}
}

// NewSingleTPSDistribution builds a single-sample TPS distribution delta.
func NewSingleTPSDistribution(tps float64, ttftMs *uint64) *TPSDistribution {
	bin := TPSBinIndex(tps)
	d := &TPSDistribution{
		Bins:   map[string]int64{strconv.Itoa(bin): 1},
		SumX10: int64(math.Round(tps * 10.0)),
		Count:  1,
	}
	if ttftMs != nil && *ttftMs > 0 && *ttftMs <= 300_000 {
		d.TTFTSumMs = int64(*ttftMs)
		d.TTFTCount = 1
	}
	return d
}

// ParseTPSDistribution unmarshals a JSON column payload; empty/null returns nil.
func ParseTPSDistribution(raw []byte) *TPSDistribution {
	if len(raw) == 0 {
		return nil
	}
	var d TPSDistribution
	if err := json.Unmarshal(raw, &d); err != nil {
		return nil
	}
	if d.Count <= 0 && len(d.Bins) == 0 && d.TTFTCount <= 0 {
		return nil
	}
	return &d
}

// Merge adds other into d with the given sign (+1 for apply, -1 for revision reversal).
func (d *TPSDistribution) Merge(other *TPSDistribution, sign int64) {
	if d == nil || other == nil || sign == 0 {
		return
	}
	if d.Bins == nil {
		d.Bins = map[string]int64{}
	}
	for k, v := range other.Bins {
		if v == 0 {
			continue
		}
		next := d.Bins[k] + v*sign
		if next <= 0 {
			delete(d.Bins, k)
		} else {
			d.Bins[k] = next
		}
	}
	d.SumX10 += other.SumX10 * sign
	if d.SumX10 < 0 {
		d.SumX10 = 0
	}
	d.Count += other.Count * sign
	if d.Count < 0 {
		d.Count = 0
	}
	d.TTFTSumMs += other.TTFTSumMs * sign
	if d.TTFTSumMs < 0 {
		d.TTFTSumMs = 0
	}
	d.TTFTCount += other.TTFTCount * sign
	if d.TTFTCount < 0 {
		d.TTFTCount = 0
	}
}

// IsEmpty reports whether the distribution holds no remaining samples.
func (d *TPSDistribution) IsEmpty() bool {
	return d == nil || (d.Count <= 0 && len(d.Bins) == 0 && d.TTFTCount <= 0)
}

// Mean returns the equal-weight arithmetic mean TPS across all samples.
func (d *TPSDistribution) Mean() (float64, bool) {
	if d == nil || d.Count <= 0 {
		return 0, false
	}
	return float64(d.SumX10) / (float64(d.Count) * 10.0), true
}

// Quantile estimates the q-th quantile (q in [0, 1], e.g. 0.50 for median, 0.99 for P99).
func (d *TPSDistribution) Quantile(q float64) (float64, bool) {
	if d == nil || d.Count <= 0 || len(d.Bins) == 0 {
		return 0, false
	}
	if d.Count == 1 {
		return d.Mean()
	}
	if q < 0 {
		q = 0
	}
	if q > 1 {
		q = 1
	}
	var counts [TPSHistogramBinCount]int64
	var total int64
	for k, v := range d.Bins {
		if v <= 0 {
			continue
		}
		idx, err := strconv.Atoi(k)
		if err != nil || idx < 0 || idx >= TPSHistogramBinCount {
			continue
		}
		counts[idx] += v
		total += v
	}
	if total <= 0 {
		return d.Mean()
	}
	target := q * float64(total)
	var cum int64
	for idx := 0; idx < TPSHistogramBinCount; idx++ {
		c := counts[idx]
		if c <= 0 {
			continue
		}
		if float64(cum+c) >= target {
			lo, hi := TPSBinBounds(idx)
			frac := (target - float64(cum)) / float64(c)
			if frac < 0 {
				frac = 0
			}
			if frac > 1 {
				frac = 1
			}
			return lo + frac*(hi-lo), true
		}
		cum += c
	}
	_, hi := TPSBinBounds(TPSHistogramBinCount - 1)
	return hi, true
}
