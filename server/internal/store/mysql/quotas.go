package mysql

import (
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"strings"

	"tokendance/internal/domain"
)

type quotaStore struct {
	db *sql.DB
}

func normalizeQuotaStatus(raw string) string {
	switch strings.ToLower(strings.TrimSpace(raw)) {
	case "ready", "auth_required", "no_quota", "unlimited", "unavailable":
		return strings.ToLower(strings.TrimSpace(raw))
	default:
		return "ready"
	}
}

func (s *quotaStore) UpsertQuotaSnapshots(
	ctx context.Context,
	installationID string,
	items []domain.QuotaUploadItem,
	nowMs int64,
) ([]domain.QuotaSnapshot, error) {
	if len(items) == 0 {
		return nil, nil
	}
	tx, err := s.db.BeginTx(ctx, nil)
	if err != nil {
		return nil, fmt.Errorf("begin quota upsert tx: %w", err)
	}
	defer tx.Rollback()

	results := make([]domain.QuotaSnapshot, 0, len(items))
	for _, item := range items {
		harnessID := strings.TrimSpace(item.HarnessID)
		if harnessID == "" || len(harnessID) > 64 {
			continue
		}
		status := normalizeQuotaStatus(item.Status)
		observedAt := item.ObservedAt
		if observedAt <= 0 {
			observedAt = nowMs
		}

		// Load existing baseline for linear burn-rate projection.
		var priorBaselineRaw []byte
		priorBaseline := make(map[string]domain.QuotaBaselineEntry)
		err := tx.QueryRowContext(ctx, `
			SELECT baseline_json
			FROM telemetry_quota_snapshots
			WHERE installation_id = ? AND harness_id = ? AND delete_at IS NULL
			FOR UPDATE`, installationID, harnessID).Scan(&priorBaselineRaw)
		if err != nil && !errors.Is(err, sql.ErrNoRows) {
			return nil, fmt.Errorf("load prior quota baseline: %w", err)
		}
		if len(priorBaselineRaw) > 0 {
			_ = json.Unmarshal(priorBaselineRaw, &priorBaseline)
		}

		enrichedWindows, nextBaseline := domain.EnrichQuotaWindows(item.Windows, observedAt, priorBaseline)
		windowsBytes, err := json.Marshal(enrichedWindows)
		if err != nil {
			return nil, fmt.Errorf("marshal quota windows: %w", err)
		}
		baselineBytes, err := json.Marshal(nextBaseline)
		if err != nil {
			return nil, fmt.Errorf("marshal quota baseline: %w", err)
		}

		var planName sql.NullString
		if item.PlanName != nil && strings.TrimSpace(*item.PlanName) != "" {
			trimmed := strings.TrimSpace(*item.PlanName)
			if len(trimmed) > 64 {
				trimmed = trimmed[:64]
			}
			planName = sql.NullString{String: trimmed, Valid: true}
		}

		_, err = tx.ExecContext(ctx, `
			INSERT INTO telemetry_quota_snapshots (
				created_at, updated_at, delete_at, extra,
				installation_id, harness_id, plan_name, quota_status,
				observed_at, windows_json, baseline_json
			) VALUES (?, ?, NULL, JSON_OBJECT(), ?, ?, ?, ?, ?, ?, ?)
			ON DUPLICATE KEY UPDATE
				updated_at = VALUES(updated_at),
				delete_at = NULL,
				plan_name = VALUES(plan_name),
				quota_status = VALUES(quota_status),
				observed_at = VALUES(observed_at),
				windows_json = VALUES(windows_json),
				baseline_json = VALUES(baseline_json)`,
			nowMs, nowMs,
			installationID, harnessID, planName, status,
			observedAt, windowsBytes, baselineBytes,
		)
		if err != nil {
			return nil, fmt.Errorf("upsert quota snapshot: %w", err)
		}

		results = append(results, domain.QuotaSnapshot{
			InstallationID: installationID,
			HarnessID:      harnessID,
			PlanName:       ptrFromNullString(planName),
			Status:         status,
			ObservedAt:     observedAt,
			Windows:        enrichedWindows,
			UpdatedAt:      nowMs,
		})
	}

	if err := tx.Commit(); err != nil {
		return nil, fmt.Errorf("commit quota snapshots: %w", err)
	}
	return results, nil
}

func (s *quotaStore) ListUserQuotas(
	ctx context.Context,
	userID string,
	installationID *string,
) ([]domain.DeviceQuotaGroup, error) {
	query := `
		SELECT installation_id, device_name, os_type, harness_id, plan_name,
		       quota_status, observed_at, windows_json, updated_at
		FROM bound_telemetry_quota_snapshots
		WHERE user_id = ? AND delete_at IS NULL`
	args := []any{userID}
	if inst, ok := dimensionID(installationID); ok {
		query += ` AND installation_id = ?`
		args = append(args, inst)
	}
	query += ` ORDER BY installation_id ASC, harness_id ASC`

	rows, err := s.db.QueryContext(ctx, query, args...)
	if err != nil {
		return nil, fmt.Errorf("query user quotas: %w", err)
	}
	defer rows.Close()

	groupOrder := make([]string, 0)
	groups := make(map[string]*domain.DeviceQuotaGroup)
	for rows.Next() {
		var instID, osType, harnessID, status string
		var devName, planName sql.NullString
		var observedAt, updatedAt int64
		var windowsRaw []byte
		if err := rows.Scan(&instID, &devName, &osType, &harnessID, &planName, &status, &observedAt, &windowsRaw, &updatedAt); err != nil {
			return nil, fmt.Errorf("scan user quota row: %w", err)
		}
		var windows []domain.QuotaWindow
		if len(windowsRaw) > 0 {
			_ = json.Unmarshal(windowsRaw, &windows)
		}
		if windows == nil {
			windows = []domain.QuotaWindow{}
		}
		grp := groups[instID]
		if grp == nil {
			grp = &domain.DeviceQuotaGroup{
				InstallationID: instID,
				DeviceName:     ptrFromNullString(devName),
				OSType:         osType,
				Quotas:         []domain.QuotaSnapshot{},
			}
			groups[instID] = grp
			groupOrder = append(groupOrder, instID)
		}
		grp.Quotas = append(grp.Quotas, domain.QuotaSnapshot{
			InstallationID: instID,
			HarnessID:      harnessID,
			PlanName:       ptrFromNullString(planName),
			Status:         status,
			ObservedAt:     observedAt,
			Windows:        windows,
			UpdatedAt:      updatedAt,
		})
	}
	if err := rows.Err(); err != nil {
		return nil, err
	}

	out := make([]domain.DeviceQuotaGroup, 0, len(groupOrder))
	for _, id := range groupOrder {
		out = append(out, *groups[id])
	}
	return out, nil
}
