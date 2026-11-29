package auth

import (
	"context"
	"strings"

	"tokendance/internal/crypto"
	"tokendance/internal/domain"
)

// ResolveOrProvisionNexUser finds the TokenDance user bound to nexUserID, or
// provisions a private active account on demand so nex_bot users require no
// separate TokenDance registration.
func (s *Service) ResolveOrProvisionNexUser(ctx context.Context, nexUserID, displayName string) (*domain.User, error) {
	nexUserID = strings.TrimSpace(nexUserID)
	if nexUserID == "" || len(nexUserID) > 64 {
		return nil, domain.NewAppError(400, "API_INVALID_ARGUMENT", "auth.invalidNexUserId", "invalid nexUserId", nil, domain.ErrInvalidArgument)
	}

	if existing, err := s.store.FindUserByNexUserID(ctx, nexUserID); err == nil {
		if existing.AccountStatus != domain.AccountStatusActive {
			return nil, domain.NewAppError(403, "ACCOUNT_ACTION_NOT_ALLOWED", "auth.accountSuspended", "user account is not active", nil, domain.ErrAccountSuspended)
		}
		return existing, nil
	} else if err != domain.ErrNotFound {
		return nil, domain.NewAppError(500, "INTERNAL_ERROR", "api.internal", "failed to lookup nex user", nil, err)
	}

	now := s.clk.Now().UTC()
	userToken, err := crypto.GenerateOpaqueToken(13)
	if err != nil {
		return nil, err
	}
	userID := "usr_" + userToken
	label := strings.TrimSpace(displayName)
	if label == "" {
		label = "NexUser"
	}
	if len(label) > 80 {
		label = label[:80]
	}

	nexCopy := nexUserID
	user := domain.User{
		UserID:                userID,
		NexUserID:             &nexCopy,
		AuthSubjectHash:       hashWithVersion(s.cfg.AuthSubjectKeys, s.cfg.AuthSubjectKeys.CurrentVersion, "nex_user:"+nexUserID),
		DisplayName:           label,
		AccountStatus:         domain.AccountStatusActive,
		LeaderboardVisibility: domain.LeaderboardVisibilityPrivate,
		TimezoneName:          "Asia/Shanghai",
		Locale:                "zh-CN",
		OnboardingCompletedAt: &now,
		ProfileVersion:        1,
		CreatedAt:             now,
		UpdatedAt:             now,
	}
	privacy := domain.UserPrivacySettings{
		UserID:               userID,
		PublicProfileEnabled: false,
		ShowBio:              false,
		ShowTokenTotal:       false,
		ShowTrends:           false,
		ShowActivityCalendar: false,
		ShowAgentBreakdown:   false,
		ShowSkillRanking:     false,
		ShowAchievements:     false,
		PrivacyVersion:       1,
		CreatedAt:            now,
		UpdatedAt:            now,
	}

	created, err := s.store.CreateNexProvisionedUserTx(ctx, user, privacy, now)
	if err == domain.ErrAccountExists {
		// Concurrent provision race: reload the winner.
		return s.store.FindUserByNexUserID(ctx, nexUserID)
	}
	if err != nil {
		return nil, domain.NewAppError(500, "INTERNAL_ERROR", "api.internal", "failed to provision nex user", nil, err)
	}
	return created, nil
}

// MintCollectorSession creates an active collector session for an already
// authenticated user (e.g. via NexBot S2S bootstrap).
func (s *Service) MintCollectorSession(ctx context.Context, user *domain.User, deviceLabel string) (*LoginResult, error) {
	if user == nil || user.AccountStatus != domain.AccountStatusActive {
		return nil, domain.NewAppError(403, "ACCOUNT_ACTION_NOT_ALLOWED", "auth.accountSuspended", "user account is not active", nil, domain.ErrAccountSuspended)
	}
	now := s.clk.Now().UTC()
	token, err := crypto.GenerateOpaqueToken(32)
	if err != nil {
		return nil, err
	}
	id, err := crypto.GenerateOpaqueToken(13)
	if err != nil {
		return nil, err
	}
	eventID, err := crypto.GenerateOpaqueToken(13)
	if err != nil {
		return nil, err
	}
	csrf := s.deriveCSRFToken(token, s.cfg.CSRFKeys.CurrentVersion)
	label := strings.TrimSpace(deviceLabel)
	if label == "" {
		label = "NexBot Collector"
	}
	if len(label) > 120 {
		label = label[:120]
	}

	credVer := uint32(1)
	if user.EmailLookupHash != nil {
		if _, cred, err := s.store.FindUserByEmailHash(ctx, *user.EmailLookupHash); err == nil && cred != nil && cred.CredentialVersion > 0 {
			credVer = cred.CredentialVersion
		}
	}

	session := domain.UserSession{
		SessionID:         "ses_" + id,
		UserID:            user.UserID,
		SessionTokenHash:  hashWithVersion(s.cfg.SessionKeys, s.cfg.SessionKeys.CurrentVersion, token),
		CSRFTokenHash:     s.ComputeCSRFHash(csrf),
		CredentialVersion: credVer,
		SessionStatus:     domain.SessionStatusActive,
		DeviceLabel:       &label,
		LastSeenAt:        now,
		IdleExpiresAt:     now.Add(s.cfg.SessionIdleTTL),
		AbsoluteExpiresAt: now.Add(s.cfg.SessionAbsoluteTTL),
		CreatedAt:         now,
		UpdatedAt:         now,
	}
	created, err := s.store.CreateSessionTx(ctx, session, domain.UserSecurityEvent{
		EventID:      "sev_" + eventID,
		UserID:       &user.UserID,
		SessionID:    &session.SessionID,
		EventType:    "login_succeeded",
		Outcome:      "success",
		CreatedAt:    now,
		MetadataJSON: map[string]interface{}{"device": label, "method": "nex_collector_bootstrap"},
	})
	if err != nil {
		return nil, domain.NewAppError(500, "INTERNAL_ERROR", "api.internal", "failed to create collector session", nil, err)
	}
	return &LoginResult{Session: created, SessionToken: token, CSRFToken: csrf, User: user}, nil
}
