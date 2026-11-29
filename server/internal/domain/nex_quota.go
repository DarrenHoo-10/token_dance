package domain

import "time"

// AnalyticsFilter scopes personal analytics queries across optional dimensions.
type AnalyticsFilter struct {
	AgentID        *string
	ProviderID     *string
	ModelID        *string
	InstallationID *string
}

// HourlyBucket is one hour-of-day (0..23) aggregated bucket for Peak Hour and
// 24h distribution charts.
type HourlyBucket struct {
	Hour            int            `json:"hour"`
	TokenTotal      string         `json:"tokenTotal"`
	OutputTokens    string         `json:"outputTokens"`
	CacheReadTokens string         `json:"cacheReadTokens"`
	RequestCount    string         `json:"requestCount"`
	CacheHitRate    *MetricDecimal `json:"cacheHitRate,omitempty"`
	OutputTPS       *MetricDecimal `json:"outputTps,omitempty"`
}

// HourlyDistributionResponse reports 24-hour activity distribution and peak hour.
type HourlyDistributionResponse struct {
	Range                 TimeRange      `json:"range"`
	TimezoneOffsetMinutes int            `json:"timezoneOffsetMinutes"`
	PeakHour              *int           `json:"peakHour"`
	Hours                 []HourlyBucket `json:"hours"`
	DataWatermarkAt       *time.Time     `json:"dataWatermarkAt"`
	AggregationVersion    uint32         `json:"aggregationVersion"`
}

// QuotaPace classifies current burn rate relative to the window reset time.
type QuotaPace string

const (
	QuotaPaceIdle    QuotaPace = "idle"
	QuotaPaceOK      QuotaPace = "ok"
	QuotaPaceTight   QuotaPace = "tight"
	QuotaPaceExhaust QuotaPace = "exhaust"
)

// QuotaWindow is one rate-limit / allowance window (e.g. 5h or weekly).
type QuotaWindow struct {
	WindowKey          string     `json:"windowKey"`
	Label              string     `json:"label,omitempty"`
	Provider           string     `json:"provider,omitempty"`
	WindowMinutes      uint64     `json:"windowMinutes"`
	UsedPercent        float64    `json:"usedPercent"`
	ResetsAt           *int64     `json:"resetsAt,omitempty"`
	BurnRatePerHour    *float64   `json:"burnRatePerHour,omitempty"`
	Pace               *QuotaPace `json:"pace,omitempty"`
	ProjectedExhaustAt *int64     `json:"projectedExhaustAt,omitempty"`
}

// QuotaBaselineEntry remembers the prior window observation for linear burn-rate estimation.
type QuotaBaselineEntry struct {
	ResetsAt    *int64  `json:"resetsAt,omitempty"`
	ObservedAt  int64   `json:"observedAt"`
	UsedPercent float64 `json:"usedPercent"`
}

// QuotaSnapshot represents one device + harness quota snapshot.
type QuotaSnapshot struct {
	InstallationID string        `json:"installationId"`
	HarnessID      string        `json:"harnessId"`
	PlanName       *string       `json:"planName,omitempty"`
	Status         string        `json:"status"`
	ObservedAt     int64         `json:"observedAt"`
	Windows        []QuotaWindow `json:"windows"`
	UpdatedAt      int64         `json:"updatedAt"`
}

// QuotaUploadItem is one harness entry submitted by a collector to /v2/telemetry/quotas.
type QuotaUploadItem struct {
	HarnessID  string        `json:"harnessId"`
	PlanName   *string       `json:"planName,omitempty"`
	Status     string        `json:"status"`
	ObservedAt int64         `json:"observedAt"`
	Windows    []QuotaWindow `json:"windows"`
}

// QuotaUploadRequest is the wire body for POST /v2/telemetry/quotas.
type QuotaUploadRequest struct {
	ProtocolVersion uint32            `json:"protocolVersion"`
	RequestID       string            `json:"requestId"`
	Quotas          []QuotaUploadItem `json:"quotas"`
}

// DeviceQuotaGroup groups quota snapshots by installation/device.
type DeviceQuotaGroup struct {
	InstallationID string          `json:"installationId"`
	DeviceName     *string         `json:"deviceName"`
	OSType         string          `json:"osType"`
	Quotas         []QuotaSnapshot `json:"quotas"`
}

// UserQuotasResponse is returned by GET /api/v1/me/quotas.
type UserQuotasResponse struct {
	Devices     []DeviceQuotaGroup `json:"devices"`
	GeneratedAt time.Time          `json:"generatedAt"`
}

// NexCollectorBootstrapResult is returned by POST /api/internal/nex/collector-bootstrap.
type NexCollectorBootstrapResult struct {
	UserID       string    `json:"userId"`
	SessionToken string    `json:"sessionToken"`
	GrantToken   string    `json:"grantToken"`
	ExpiresAt    time.Time `json:"expiresAt"`
}
