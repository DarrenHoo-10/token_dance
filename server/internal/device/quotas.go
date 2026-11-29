package device

import (
	"context"
	"errors"

	"tokendance/internal/domain"
)

// UpsertQuotaSnapshots verifies installation ownership and binding version, then
// stores the latest device quota readings with linear burn-rate projections.
func (s *Service) UpsertQuotaSnapshots(
	ctx context.Context,
	userID, installationID string,
	bindingStatusVersion uint64,
	items []domain.QuotaUploadItem,
) ([]domain.QuotaSnapshot, error) {
	inst, err := s.store.GetInstallation(ctx, installationID, userID)
	if err != nil {
		if errors.Is(err, domain.ErrNotFound) {
			return nil, domain.NewAppError(403, "DEVICE_USER_MISMATCH", "device.userMismatch", "installation does not belong to authenticated user", nil, domain.ErrInstallationUserMismatch)
		}
		return nil, domain.NewAppError(500, "INTERNAL_ERROR", "api.internal", "failed to load installation", nil, err)
	}
	if inst.InstallationStatus == domain.InstallationStatusRevoked || inst.RevokedAt != nil {
		return nil, domain.NewAppError(401, "DEVICE_REVOKED", "device.revoked", "device has been revoked", nil, domain.ErrDeviceRevoked)
	}
	if inst.InstallationStatus == domain.InstallationStatusDisabled || inst.DisabledAt != nil {
		return nil, domain.NewAppError(403, "DEVICE_DISABLED", "device.disabled", "device is paused", nil, domain.ErrDeviceDisabled)
	}
	if bindingStatusVersion > 0 && inst.StatusVersion != bindingStatusVersion {
		return nil, domain.NewAppError(409, "DEVICE_BINDING_VERSION_MISMATCH", "device.bindingVersionMismatch", "installation binding status version mismatch", nil, domain.ErrBindingVersionMismatch)
	}
	if s.quotaStore == nil {
		return nil, domain.NewAppError(503, "QUOTA_STORE_UNAVAILABLE", "api.unavailable", "quota storage unavailable", nil, nil)
	}
	nowMs := s.clk.Now().UTC().UnixMilli()
	snaps, err := s.quotaStore.UpsertQuotaSnapshots(ctx, installationID, items, nowMs)
	if err != nil {
		return nil, domain.NewAppError(500, "INTERNAL_ERROR", "api.internal", "failed to store quota snapshots", nil, err)
	}
	return snaps, nil
}
