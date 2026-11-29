package httpapi

import (
	"context"
	"time"

	"github.com/go-chi/chi/v5"

	"tokendance/internal/analytics"
	"tokendance/internal/auth"
	"tokendance/internal/device"
	"tokendance/internal/export"
	"tokendance/internal/leaderboard"
	"tokendance/internal/media"
	"tokendance/internal/privacy"
	"tokendance/internal/profile"
	"tokendance/internal/search"
	"tokendance/internal/teams"
)

func NewRouter(
	authService *auth.Service,
	profileService *profile.Service,
	privacyService *privacy.Service,
	analyticsService *analytics.Service,
	deviceService *device.Service,
	exportService *export.Service,
	mediaService *media.Service,
	searchService *search.Service,
	leaderboardService *leaderboard.Service,
) *chi.Mux {
	return NewRouterWithTeams(
		authService,
		profileService,
		privacyService,
		analyticsService,
		deviceService,
		exportService,
		mediaService,
		searchService,
		leaderboardService,
		nil,
		nil,
	)
}

func NewRouterWithReadiness(
	authService *auth.Service,
	profileService *profile.Service,
	privacyService *privacy.Service,
	analyticsService *analytics.Service,
	deviceService *device.Service,
	exportService *export.Service,
	mediaService *media.Service,
	searchService *search.Service,
	leaderboardService *leaderboard.Service,
	readinessChecker func(ctx context.Context) error,
) *chi.Mux {
	return NewRouterWithTeams(
		authService,
		profileService,
		privacyService,
		analyticsService,
		deviceService,
		exportService,
		mediaService,
		searchService,
		leaderboardService,
		nil,
		readinessChecker,
	)
}

func NewRouterWithTeams(
	authService *auth.Service,
	profileService *profile.Service,
	privacyService *privacy.Service,
	analyticsService *analytics.Service,
	deviceService *device.Service,
	exportService *export.Service,
	mediaService *media.Service,
	searchService *search.Service,
	leaderboardService *leaderboard.Service,
	teamsService *teams.Service,
	readinessChecker func(ctx context.Context) error,
) *chi.Mux {
	r := chi.NewRouter()

	mw := NewMiddlewareWithConfig(authService, authService.Config())
	handlers := NewHandlersWithTeams(
		authService,
		profileService,
		privacyService,
		analyticsService,
		deviceService,
		exportService,
		mediaService,
		searchService,
		leaderboardService,
		teamsService,
		readinessChecker,
	)

	// Global Middlewares
	r.Use(mw.RequestIDMiddleware)
	r.Use(mw.LoggerMiddleware)
	r.Use(mw.Recoverer)
	r.Use(mw.SessionResolver)

	// Health routes (unversioned)
	r.Get("/healthz", handlers.Healthz)
	r.Get("/readyz", handlers.Readyz)

	// Collector /v1 endpoints
	r.Route("/v1", func(cr chi.Router) {
		cr.Use(mw.RateLimit(120, time.Minute))
		cr.Get("/update-policy", handlers.GetUpdatePolicy)
		cr.Get("/model-aliases", handlers.GetModelAliases)
		cr.Post("/installations/claim", handlers.ClaimInstallation)
		cr.Post("/installations/register", handlers.RegisterInstallation)
		cr.Post("/installations/rebind", handlers.RebindInstallation)
		cr.Post("/telemetry/batches", handlers.TelemetryUpgradeRequired)
		cr.Post("/telemetry/ingest", handlers.TelemetryUpgradeRequired)
		cr.Post("/telemetry/aggregates", handlers.TelemetryUpgradeRequired)
		cr.Get("/telemetry/cursor", handlers.TelemetryUpgradeRequired)
	})

	// Collector /v2 endpoints
	r.Route("/v2", func(cr chi.Router) {
		cr.Use(mw.RateLimit(120, time.Minute))
		cr.Get("/telemetry/capabilities", handlers.GetTelemetryCapabilities)
		cr.Post("/telemetry/events", handlers.IngestTelemetryEventsV2)
		cr.Post("/telemetry/quotas", handlers.IngestTelemetryQuotasV2)
	})

	// Internal S2S routes for nex_bot Core BFF (HMAC authenticated)
	r.Route("/api/internal/nex", func(nr chi.Router) {
		nr.Use(mw.RequireNexInternalAuth)
		nr.Post("/collector-bootstrap", handlers.NexCollectorBootstrap)
		nr.Get("/summary", handlers.GetSummary)
		nr.Get("/trends/tokens", handlers.GetTokenTrends)
		nr.Get("/breakdowns/agents", handlers.GetAgentBreakdowns)
		nr.Get("/breakdowns/models", handlers.GetModelBreakdowns)
		nr.Get("/skills", handlers.GetSkills)
		nr.Get("/calendar", handlers.GetCalendar)
		nr.Get("/hourly-distribution", handlers.GetHourlyDistribution)
		nr.Get("/filter-options", handlers.GetFilterOptions)
		nr.Get("/quotas", handlers.GetUserQuotas)
		nr.Get("/devices", handlers.ListDevices)
	})

	// User Web API /api/v1
	r.Route("/api/v1", func(api chi.Router) {
		// Public Auth routes
		api.Route("/auth", func(ar chi.Router) {
			ar.Use(mw.RateLimit(60, time.Minute))
			ar.Post("/register/code", handlers.RequestRegisterCode)
			ar.Post("/register", handlers.Register)
			ar.Post("/login", handlers.Login)
			ar.Post("/desktop/exchange", handlers.ExchangeDesktop)
			ar.Get("/session", handlers.GetSession)
			ar.Post("/password/code", handlers.RequestPasswordReset)
			ar.Post("/password/reset", handlers.ResetPassword)

			// Protected Auth routes
			ar.Group(func(pr chi.Router) {
				pr.Use(mw.RequireAuth)
				pr.Use(mw.RequireCSRF)
				pr.Post("/logout", handlers.Logout)
				pr.Post("/desktop/authorize", handlers.AuthorizeDesktop)
				pr.Get("/sessions", handlers.ListSessions)
				pr.Delete("/sessions/{id}", handlers.RevokeSessionByID)
				pr.Post("/sessions/revoke-others", handlers.RevokeOtherSessions)
			})
		})

		// Public Routes (no auth required)
		api.Route("/public", func(pr chi.Router) {
			pr.Use(mw.RateLimit(120, time.Minute))
			pr.Get("/users/{handle}", handlers.GetPublicProfile)
			pr.Get("/users/{handle}/trends", handlers.GetPublicTrends)
			pr.Get("/users/{handle}/skills", handlers.GetPublicSkills)
			pr.Get("/search", handlers.Search)
			pr.Get("/leaderboards", handlers.GetLeaderboards)
			pr.Get("/leaderboards/stats", handlers.GetLeaderboardsStats)
			pr.Get("/avatars/{id}", handlers.GetAvatarContent)
			pr.Get("/compare", handlers.CompareUsers)
		})

		// Protected /me Routes
		api.Route("/me", func(mr chi.Router) {
			mr.Use(mw.RequireAuth)

			// Onboarding & Profile
			mr.With(mw.RequireCSRF).Post("/onboarding", handlers.CompleteOnboarding)
			mr.Get("/profile", handlers.GetProfile)
			mr.With(mw.RequireCSRF).Patch("/profile", handlers.UpdateProfile)

			// Privacy
			mr.Get("/privacy", handlers.GetPrivacy)
			mr.With(mw.RequireCSRF).Patch("/privacy", handlers.UpdatePrivacy)
			mr.Get("/public-preview", handlers.GetPublicPreview)

			// Media / Avatar
			mr.With(mw.RequireCSRF).Post("/avatar-upload-intents", handlers.CreateAvatarIntent)
			mr.With(mw.RequireCSRF).Put("/avatar-upload-intents/{id}/content", handlers.UploadAvatarContent)
			mr.With(mw.RequireCSRF).Post("/avatar-upload-intents/{id}/complete", handlers.CompleteAvatarIntent)
			mr.With(mw.RequireCSRF).Delete("/avatar", handlers.ClearAvatar)

			// Analytics
			mr.Get("/summary", handlers.GetSummary)
			mr.Get("/leaderboards", handlers.GetMyLeaderboards)
			mr.Get("/trends/tokens", handlers.GetTokenTrends)
			mr.Get("/breakdowns/agents", handlers.GetAgentBreakdowns)
			mr.Get("/breakdowns/models", handlers.GetModelBreakdowns)
			mr.Get("/skills", handlers.GetSkills)
			mr.Get("/calendar", handlers.GetCalendar)
			mr.Get("/hourly-distribution", handlers.GetHourlyDistribution)
			mr.Get("/quotas", handlers.GetUserQuotas)
			mr.Get("/activity", handlers.GetActivity)
			mr.Get("/filter-options", handlers.GetFilterOptions)

			// Devices
			mr.Get("/devices", handlers.ListDevices)
			mr.With(mw.RequireCSRF).Post("/device-bindings", handlers.CreateDeviceBinding)
			mr.With(mw.RequireCSRF).Post("/device-grants", handlers.CreateDeviceGrant)
			mr.With(mw.RequireCSRF).Delete("/device-bindings/{id}", handlers.CancelDeviceBinding)
			mr.With(mw.RequireCSRF).Patch("/devices/{id}", handlers.UpdateDevice)
			mr.With(mw.RequireCSRF).Post("/devices/{id}/pause", handlers.PauseDevice)
			mr.With(mw.RequireCSRF).Post("/devices/{id}/resume", handlers.ResumeDevice)
			mr.With(mw.RequireCSRF).Delete("/devices/{id}", handlers.RevokeDevice)

			// Export
			mr.With(mw.RequireCSRF).Post("/exports", handlers.CreateExport)
			mr.Get("/exports", handlers.ListExports)
			mr.Get("/exports/{id}", handlers.GetExport)
			mr.Get("/exports/{id}/download", handlers.DownloadExport)

			// Deletion
			mr.With(mw.RequireCSRF).Post("/deletion-requests", handlers.RequestDeletion)
			mr.Get("/deletion-requests/{id}", handlers.GetDeletion)
			mr.With(mw.RequireCSRF).Post("/deletion-requests/{id}/cancel", handlers.CancelDeletion)

			mr.Get("/team", handlers.GetMyTeam)
			mr.Get("/team-invitations", handlers.GetMyTeamInvitations)
		})

		api.Group(func(tr chi.Router) {
			tr.Use(mw.RequireAuth)
			tr.Use(mw.RateLimit(30, time.Minute))

			tr.With(mw.RequireCSRF).Post("/teams", handlers.CreateTeam)
			tr.Route("/teams/{teamId}", func(t chi.Router) {
				t.Get("/", handlers.GetTeam)
				t.With(mw.RequireCSRF).Patch("/", handlers.PatchTeam)

				t.Get("/members", handlers.ListTeamMembers)
				t.Get("/members/{membershipId}", handlers.GetTeamMember)
				t.With(mw.RequireCSRF).Patch("/members/{membershipId}/role", handlers.ChangeMemberRole)
				t.With(mw.RequireCSRF).Post("/members/{membershipId}/remove", handlers.RemoveMember)

				t.Get("/invitations", handlers.ListTeamInvitations)
				t.With(mw.RequireCSRF).Post("/invitations", handlers.CreateInvitation)
				t.With(mw.RequireCSRF).Post("/invitations/{invitationId}/revoke", handlers.RevokeInvitation)
				t.With(mw.RequireCSRF).Post("/invitations/{invitationId}/resend", handlers.ResendInvitation)

				t.Get("/invite-links", handlers.ListInviteLinks)
				t.With(mw.RequireCSRF).Post("/invite-links", handlers.CreateInviteLink)
				t.With(mw.RequireCSRF).Post("/invite-links/{linkId}/share-url", handlers.InviteLinkShareURL)
				t.With(mw.RequireCSRF).Post("/invite-links/{linkId}/revoke", handlers.RevokeInviteLink)
				t.With(mw.RequireCSRF).Post("/invite-links/{linkId}/regenerate", handlers.RegenerateInviteLink)

				t.Get("/my-sharing", handlers.GetMySharing)
				t.With(mw.RequireCSRF).Patch("/my-sharing", handlers.UpdateMySharing)

				t.Get("/analysis", handlers.GetTeamAnalysis)
				t.Get("/filter-options", handlers.GetTeamFilterOptions)

				t.With(mw.RequireCSRF).Post("/exports", handlers.CreateTeamExport)
				t.Get("/exports", handlers.ListTeamExports)
				t.Get("/exports/{exportId}", handlers.GetTeamExport)
				t.Get("/exports/{exportId}/content", handlers.DownloadTeamExport)

				t.With(mw.RequireCSRF).Post("/leave", handlers.LeaveTeam)
				t.With(mw.RequireCSRF).Post("/transfer-ownership", handlers.TransferOwnership)
				t.With(mw.RequireCSRF).Post("/dissolve", handlers.DissolveTeam)

				t.Get("/audit-events", handlers.ListTeamAuditEvents)

				t.With(mw.RequireCSRF).Post("/avatar-upload-intents", handlers.CreateTeamAvatarIntent)
				t.With(mw.RequireCSRF).Put("/avatar-upload-intents/{objectId}/content", handlers.UploadTeamAvatarContent)
				t.With(mw.RequireCSRF).Post("/avatar-upload-intents/{objectId}/complete", handlers.CompleteTeamAvatar)
				t.With(mw.RequireCSRF).Delete("/avatar", handlers.ClearTeamAvatar)
				t.Get("/avatar/content", handlers.GetTeamAvatarContent)
			})

			tr.Get("/team-invitations/{invitationId}", handlers.GetInvitationPreview)
			tr.With(mw.RequireCSRF).Post("/team-invitations/{invitationId}/accept", handlers.AcceptInvitation)
			tr.With(mw.RequireCSRF).Post("/team-invite-links/{linkId}/preview", handlers.PreviewInviteLink)
			tr.With(mw.RequireCSRF, mw.RateLimit(10, time.Minute)).Post("/team-invite-links/{linkId}/accept", handlers.AcceptInviteLink)
		})
	})

	return r
}
