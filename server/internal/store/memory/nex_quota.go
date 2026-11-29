package memory

import (
	"context"
	"sort"
	"strings"
	"time"

	"tokendance/internal/domain"
)

type memoryQuotaSnapshot struct {
	snapshot domain.QuotaSnapshot
	baseline map[string]domain.QuotaBaselineEntry
}

func (m *MemoryStore) FindUserByNexUserID(ctx context.Context, nexUserID string) (*domain.User, error) {
	m.mu.RLock()
	defer m.mu.RUnlock()
	for _, u := range m.users {
		if u.NexUserID != nil && *u.NexUserID == nexUserID && u.AccountStatus != domain.AccountStatusDeleted {
			copyU := *u
			return &copyU, nil
		}
	}
	return nil, domain.ErrNotFound
}

func (m *MemoryStore) BindNexUserID(ctx context.Context, userID, nexUserID string, now time.Time) error {
	m.mu.Lock()
	defer m.mu.Unlock()
	for id, u := range m.users {
		if id != userID && u.NexUserID != nil && *u.NexUserID == nexUserID {
			return domain.ErrConflict
		}
	}
	u, ok := m.users[userID]
	if !ok {
		return domain.ErrNotFound
	}
	if u.NexUserID != nil && *u.NexUserID != nexUserID {
		return domain.ErrConflict
	}
	idCopy := nexUserID
	u.NexUserID = &idCopy
	u.UpdatedAt = now
	return nil
}

func (m *MemoryStore) CreateNexProvisionedUserTx(ctx context.Context, user domain.User, privacy domain.UserPrivacySettings, now time.Time) (*domain.User, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	if user.NexUserID != nil {
		for _, existing := range m.users {
			if existing.NexUserID != nil && *existing.NexUserID == *user.NexUserID {
				return nil, domain.ErrAccountExists
			}
		}
	}
	u := user
	if u.CreatedAt.IsZero() {
		u.CreatedAt = now
	}
	if u.UpdatedAt.IsZero() {
		u.UpdatedAt = now
	}
	m.users[u.UserID] = &u
	p := privacy
	m.privacySettings[p.UserID] = &p
	m.insertZeroWindowScoresLocked(u.UserID, u.CreatedAt, now)
	out := u
	return &out, nil
}

func (m *MemoryStore) UpsertQuotaSnapshots(
	ctx context.Context,
	installationID string,
	items []domain.QuotaUploadItem,
	nowMs int64,
) ([]domain.QuotaSnapshot, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	if m.quotaSnapshots == nil {
		m.quotaSnapshots = make(map[string]*memoryQuotaSnapshot)
	}
	results := make([]domain.QuotaSnapshot, 0, len(items))
	for _, item := range items {
		harnessID := strings.TrimSpace(item.HarnessID)
		if harnessID == "" {
			continue
		}
		key := installationID + "|" + harnessID
		observedAt := item.ObservedAt
		if observedAt <= 0 {
			observedAt = nowMs
		}
		var prior map[string]domain.QuotaBaselineEntry
		if existing := m.quotaSnapshots[key]; existing != nil {
			prior = existing.baseline
		}
		enriched, nextBase := domain.EnrichQuotaWindows(item.Windows, observedAt, prior)
		status := strings.ToLower(strings.TrimSpace(item.Status))
		if status == "" {
			status = "ready"
		}
		snap := domain.QuotaSnapshot{
			InstallationID: installationID,
			HarnessID:      harnessID,
			PlanName:       item.PlanName,
			Status:         status,
			ObservedAt:     observedAt,
			Windows:        enriched,
			UpdatedAt:      nowMs,
		}
		m.quotaSnapshots[key] = &memoryQuotaSnapshot{snapshot: snap, baseline: nextBase}
		results = append(results, snap)
	}
	return results, nil
}

func (m *MemoryStore) ListUserQuotas(
	ctx context.Context,
	userID string,
	installationID *string,
) ([]domain.DeviceQuotaGroup, error) {
	m.mu.RLock()
	defer m.mu.RUnlock()
	groups := make(map[string]*domain.DeviceQuotaGroup)
	for _, rec := range m.quotaSnapshots {
		inst, ok := m.installations[rec.snapshot.InstallationID]
		if !ok || inst.UserID != userID || inst.InstallationStatus == domain.InstallationStatusRevoked {
			continue
		}
		if installationID != nil && *installationID != "" && *installationID != "all" && inst.InstallationID != *installationID {
			continue
		}
		grp := groups[inst.InstallationID]
		if grp == nil {
			grp = &domain.DeviceQuotaGroup{
				InstallationID: inst.InstallationID,
				DeviceName:     inst.DeviceName,
				OSType:         inst.OSType,
			}
			groups[inst.InstallationID] = grp
		}
		grp.Quotas = append(grp.Quotas, rec.snapshot)
	}
	out := make([]domain.DeviceQuotaGroup, 0, len(groups))
	for _, grp := range groups {
		sort.Slice(grp.Quotas, func(i, j int) bool { return grp.Quotas[i].HarnessID < grp.Quotas[j].HarnessID })
		out = append(out, *grp)
	}
	sort.Slice(out, func(i, j int) bool { return out[i].InstallationID < out[j].InstallationID })
	return out, nil
}

func (m *MemoryStore) GetPersonalSummaryEx(ctx context.Context, userID string, r domain.TimeRange, filter domain.AnalyticsFilter) (*domain.PersonalSummary, error) {
	return m.GetPersonalSummaryFiltered(ctx, userID, r, filter.AgentID, filter.ModelID)
}

func (m *MemoryStore) GetTokenTrendEx(ctx context.Context, userID string, r domain.TimeRange, mode string, filter domain.AnalyticsFilter) (*domain.TrendResponse, error) {
	return m.GetTokenTrend(ctx, userID, r, mode, filter.AgentID, filter.ProviderID, filter.ModelID)
}

func (m *MemoryStore) GetAgentBreakdownEx(ctx context.Context, userID string, r domain.TimeRange, filter domain.AnalyticsFilter) (*domain.BreakdownResponse, error) {
	return m.GetAgentBreakdownFiltered(ctx, userID, r, filter.AgentID, filter.ModelID)
}

func (m *MemoryStore) GetModelBreakdownEx(ctx context.Context, userID string, r domain.TimeRange, filter domain.AnalyticsFilter) (*domain.BreakdownResponse, error) {
	return m.GetModelBreakdownFiltered(ctx, userID, r, filter.AgentID)
}

func (m *MemoryStore) GetSkillRankingEx(ctx context.Context, userID string, r domain.TimeRange, filter domain.AnalyticsFilter) (*domain.SkillsResponse, error) {
	return m.GetSkillRankingFiltered(ctx, userID, r, filter.AgentID)
}

func (m *MemoryStore) GetActivityCalendarEx(ctx context.Context, userID string, r domain.TimeRange, filter domain.AnalyticsFilter) (*domain.CalendarResponse, error) {
	return m.GetActivityCalendar(ctx, userID, r)
}

func (m *MemoryStore) GetHourlyDistribution(ctx context.Context, userID string, r domain.TimeRange, filter domain.AnalyticsFilter, tzOffsetMinutes int) (*domain.HourlyDistributionResponse, error) {
	hours := make([]domain.HourlyBucket, 24)
	for h := 0; h < 24; h++ {
		hours[h] = domain.HourlyBucket{
			Hour:            h,
			TokenTotal:      "0",
			OutputTokens:    "0",
			CacheReadTokens: "0",
			RequestCount:    "0",
		}
	}
	return &domain.HourlyDistributionResponse{
		Range:                 r,
		TimezoneOffsetMinutes: tzOffsetMinutes,
		Hours:                 hours,
		AggregationVersion:    2,
	}, nil
}

func (m *MemoryStore) GetFilterOptionsEx(ctx context.Context, userID string, r *domain.TimeRange) (*domain.FilterOptions, error) {
	var opts *domain.FilterOptions
	var err error
	if r == nil {
		opts, err = m.GetFilterOptions(ctx, userID)
	} else {
		opts, err = m.GetFilterOptionsInRange(ctx, userID, *r)
	}
	if err != nil {
		return nil, err
	}
	m.mu.RLock()
	defer m.mu.RUnlock()
	for _, d := range m.installations {
		if d.UserID == userID && d.InstallationStatus != domain.InstallationStatusRevoked {
			opts.Devices = append(opts.Devices, domain.FilterDevice{
				InstallationID: d.InstallationID,
				DeviceName:     d.DeviceName,
				OSType:         d.OSType,
				LastSeenAt:     d.LastSeenAt,
			})
		}
	}
	sort.Slice(opts.Devices, func(i, j int) bool { return opts.Devices[i].InstallationID < opts.Devices[j].InstallationID })
	return opts, nil
}
