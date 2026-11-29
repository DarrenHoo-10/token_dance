package mysql

import (
	"context"
	"database/sql"
	"errors"
	"fmt"
	"math"
	"sort"
	"strings"
	"time"

	"tokendance/internal/domain"
	"tokendance/internal/modelalias"
)

func bigIntPtr(v int64, supported bool) *domain.MetricBigInt {
	if !supported {
		return &domain.MetricBigInt{Supported: false}
	}
	s := fmt.Sprintf("%d", v)
	return &domain.MetricBigInt{Value: &s, Supported: true}
}

func u64StrPtr(v uint64) *string {
	s := fmt.Sprintf("%d", v)
	return &s
}

func exclusiveModelHarnessFilterEx(
	grain, column string,
	hasAgent, hasInst bool,
	userID string,
	fromMs, toMs int64,
	agent, inst, model string,
) (string, []any) {
	query := ` AND ` + column + ` IN (
		SELECT m.harness_id
		FROM bound_telemetry_model_metrics m
		JOIN telemetry_models tm ON tm.id = m.model_key
		WHERE m.user_id = ? AND m.grain = '` + grain + `' AND m.delete_at IS NULL
		  AND m.bucket_start >= ? AND m.bucket_start <= ?`
	args := []any{userID, fromMs, toMs}
	query, args = appendDim(query, args, "m.harness_id", agent, hasAgent)
	query, args = appendDim(query, args, "m.installation_id", inst, hasInst)
	query += `
		GROUP BY m.harness_id
		HAVING COUNT(DISTINCT tm.model_id) = 1 AND MIN(tm.model_id) = ?)`
	return query, append(args, model)
}

func (s *analyticsStore) exclusiveModelTokensEx(
	ctx context.Context,
	userID, grain string,
	fromMs, toMs int64,
	agent string, hasAgent bool,
	inst string, hasInst bool,
	model string,
) (uint64, error) {
	query := `
		SELECT CAST(COALESCE(SUM(m.exact_token_total + m.derived_token_total), 0) AS UNSIGNED)
		FROM bound_telemetry_model_metrics m
		JOIN telemetry_models tm ON tm.id = m.model_key
		WHERE m.user_id = ? AND m.grain = '` + grain + `' AND m.delete_at IS NULL
		  AND m.bucket_start >= ? AND m.bucket_start <= ?
		  AND tm.model_id = ?`
	args := []any{userID, fromMs, toMs, model}
	query, args = appendDim(query, args, "m.harness_id", agent, hasAgent)
	query, args = appendDim(query, args, "m.installation_id", inst, hasInst)
	filterSQL, filterArgs := exclusiveModelHarnessFilterEx(grain, "m.harness_id", hasAgent, hasInst, userID, fromMs, toMs, agent, inst, model)
	query += filterSQL
	args = append(args, filterArgs...)
	var tokens uint64
	if err := s.db.QueryRowContext(ctx, query, args...).Scan(&tokens); err != nil {
		return 0, fmt.Errorf("query exclusive model tokens ex: %w", err)
	}
	return tokens, nil
}

func (s *analyticsStore) queryTPSDistributionsByKey(
	ctx context.Context,
	userID, grain string,
	fromMs, toMs int64,
	keyExpr string,
	keyArgs []any,
	joinModels bool,
	agent string, hasAgent bool,
	inst string, hasInst bool,
	provider string, hasProvider bool,
	model string, hasModel bool,
) (map[string]*domain.TPSDistribution, error) {
	query := `
		SELECT ` + keyExpr + ` AS grp_key, m.tps_distribution_json
		FROM bound_telemetry_model_metrics m`
	args := make([]any, 0, len(keyArgs)+8)
	args = append(args, keyArgs...)
	if joinModels || hasProvider || hasModel {
		query += ` JOIN telemetry_models tm ON tm.id = m.model_key`
	}
	query += `
		WHERE m.user_id = ? AND m.grain = '` + grain + `' AND m.delete_at IS NULL
		  AND m.bucket_start >= ? AND m.bucket_start <= ?
		  AND m.tps_distribution_json IS NOT NULL`
	args = append(args, userID, fromMs, toMs)
	query, args = appendDim(query, args, "m.harness_id", agent, hasAgent)
	query, args = appendDim(query, args, "m.installation_id", inst, hasInst)
	query, args = appendDim(query, args, "tm.provider_id", provider, hasProvider)
	query, args = appendDim(query, args, "tm.model_id", model, hasModel)

	rows, err := s.db.QueryContext(ctx, query, args...)
	if err != nil {
		return nil, err
	}
	defer rows.Close()

	out := make(map[string]*domain.TPSDistribution)
	for rows.Next() {
		var key string
		var raw sql.NullString
		if err := rows.Scan(&key, &raw); err != nil {
			return nil, err
		}
		if !raw.Valid || raw.String == "" {
			continue
		}
		parsed := domain.ParseTPSDistribution([]byte(raw.String))
		if parsed == nil || parsed.IsEmpty() {
			continue
		}
		acc := out[key]
		if acc == nil {
			acc = &domain.TPSDistribution{}
			out[key] = acc
		}
		acc.Merge(parsed, 1)
	}
	return out, rows.Err()
}

// GetPersonalSummaryEx returns the full personal summary including paired TPS,
// cache hit rate, cache/reasoning breakdown, deduplicated session counts, tool/skill
// counts, code diff stats, and optional installationId filtering.
func (s *analyticsStore) GetPersonalSummaryEx(
	ctx context.Context,
	userID string,
	r domain.TimeRange,
	filter domain.AnalyticsFilter,
) (*domain.PersonalSummary, error) {
	uAuth := &authStore{db: s.db}
	u, err := uAuth.FindUserByID(ctx, userID)
	if err != nil {
		return nil, err
	}

	grain, fromMs, toMs, err := analyticsMetricBucketRange(r)
	if err != nil {
		return nil, err
	}
	agent, hasAgent := dimensionID(filter.AgentID)
	model, hasModel := dimensionID(filter.ModelID)
	inst, hasInst := dimensionID(filter.InstallationID)

	var rowCount int
	var totalTokens uint64
	var inputTokensNull, outputTokensNull, cacheReadNull, cacheWriteNull, reasoningNull sql.NullInt64
	var eligibleInputNull, eligibleReadNull sql.NullInt64
	var cachePairKnown, usageObserved, modelReqCount int64
	var tpsEligibleOutNull, tpsEligibleDurNull sql.NullInt64
	var tpsPairKnown int64
	var minAggVerNull, maxAggVerNull sql.NullInt64
	var maxComputedAtNull sql.NullTime

	modelQuery := `
		SELECT
			COUNT(*),
			CAST(COALESCE(SUM(m.exact_token_total + m.derived_token_total), 0) AS UNSIGNED),
			SUM(m.input_context_tokens),
			SUM(m.output_tokens),
			SUM(m.cache_read_tokens),
			SUM(m.cache_write_tokens),
			SUM(m.reasoning_tokens),
			SUM(m.cache_eligible_input_tokens),
			SUM(m.cache_eligible_read_tokens),
			CAST(COALESCE(SUM(m.cache_pair_known_count), 0) AS SIGNED),
			CAST(COALESCE(SUM(m.usage_observed_count), 0) AS SIGNED),
			CAST(COALESCE(SUM(m.model_request_count), 0) AS SIGNED),
			SUM(m.tps_eligible_output_tokens),
			SUM(m.tps_eligible_duration_ms),
			CAST(COALESCE(SUM(m.tps_pair_known_count), 0) AS SIGNED),
			MIN(m.metric_semantics_version),
			MAX(m.metric_semantics_version),
			FROM_UNIXTIME(MAX(m.updated_at) / 1000)
		FROM bound_telemetry_model_metrics m`
	modelArgs := []any{userID, fromMs, toMs}
	if hasModel {
		modelQuery += ` JOIN telemetry_models tm ON tm.id = m.model_key`
	}
	modelQuery += `
		WHERE m.user_id = ? AND m.grain = '` + grain + `' AND m.delete_at IS NULL
		  AND m.bucket_start >= ? AND m.bucket_start <= ?`
	modelQuery, modelArgs = appendDim(modelQuery, modelArgs, "m.harness_id", agent, hasAgent)
	modelQuery, modelArgs = appendDim(modelQuery, modelArgs, "m.installation_id", inst, hasInst)
	modelQuery, modelArgs = appendDim(modelQuery, modelArgs, "tm.model_id", model, hasModel)
	err = s.db.QueryRowContext(ctx, modelQuery, modelArgs...).Scan(
		&rowCount, &totalTokens,
		&inputTokensNull, &outputTokensNull, &cacheReadNull, &cacheWriteNull, &reasoningNull,
		&eligibleInputNull, &eligibleReadNull, &cachePairKnown, &usageObserved, &modelReqCount,
		&tpsEligibleOutNull, &tpsEligibleDurNull, &tpsPairKnown,
		&minAggVerNull, &maxAggVerNull, &maxComputedAtNull,
	)
	if err != nil && !errors.Is(err, sql.ErrNoRows) {
		return nil, fmt.Errorf("failed to query personal summary ex tokens: %w", err)
	}

	var harnessRows int
	var codeLines, codeAdded, codeRemoved, codeFiles uint64
	var toolCalls, skillUses int64
	var activeDurationNull, messageCountNull, userMsgNull sql.NullInt64
	var codeRecords, durationRecords, messageRecords int
	var harnessWatermark sql.NullTime
	harnessQuery := `
		SELECT
			COUNT(*),
			COALESCE(SUM(code_generated_lines), 0),
			COALESCE(SUM(code_added_lines), 0),
			COALESCE(SUM(code_removed_lines), 0),
			COALESCE(SUM(code_file_touch_count), 0),
			CAST(COALESCE(SUM(tool_call_count), 0) AS SIGNED),
			CAST(COALESCE(SUM(skill_use_count), 0) AS SIGNED),
			SUM(active_duration_ms),
			SUM(turn_started_count + turn_completed_count),
			SUM(user_turn_started_count),
			CAST(COALESCE(SUM(code_known_count), 0) AS UNSIGNED),
			CAST(COALESCE(SUM(duration_known_count), 0) AS UNSIGNED),
			CAST(COALESCE(SUM(message_known_count), 0) AS UNSIGNED),
			` + telemetryWatermarkSQL + `
		FROM bound_telemetry_harness_metrics
		WHERE user_id = ? AND grain = '` + grain + `' AND delete_at IS NULL
		  AND bucket_start >= ? AND bucket_start <= ?`
	harnessArgs := []any{userID, fromMs, toMs}
	harnessQuery, harnessArgs = appendDim(harnessQuery, harnessArgs, "harness_id", agent, hasAgent)
	harnessQuery, harnessArgs = appendDim(harnessQuery, harnessArgs, "installation_id", inst, hasInst)
	if hasModel {
		fSQL, fArgs := exclusiveModelHarnessFilterEx(grain, "harness_id", hasAgent, hasInst, userID, fromMs, toMs, agent, inst, model)
		harnessQuery += fSQL
		harnessArgs = append(harnessArgs, fArgs...)
	}
	err = s.db.QueryRowContext(ctx, harnessQuery, harnessArgs...).Scan(
		&harnessRows, &codeLines, &codeAdded, &codeRemoved, &codeFiles,
		&toolCalls, &skillUses, &activeDurationNull, &messageCountNull, &userMsgNull,
		&codeRecords, &durationRecords, &messageRecords, &harnessWatermark,
	)
	if err != nil && !errors.Is(err, sql.ErrNoRows) {
		return nil, fmt.Errorf("failed to query personal summary ex harness: %w", err)
	}
	if harnessRows > rowCount {
		rowCount = harnessRows
	}
	maxNullTime(&maxComputedAtNull, harnessWatermark)

	// Deduplicated main & child session counts across the requested window via telemetry_bucket_entities.
	var mainSessions, childSessions int64
	sessionQuery := `
		SELECT
			COUNT(DISTINCT CASE WHEN e.parent_key IS NULL THEN CONCAT(e.installation_id, ':', e.harness_id, ':', HEX(e.entity_key)) END),
			COUNT(DISTINCT CASE WHEN e.parent_key IS NOT NULL THEN CONCAT(e.installation_id, ':', e.harness_id, ':', HEX(e.entity_key)) END)
		FROM telemetry_bucket_entities e
		JOIN installations i ON i.installation_id = e.installation_id
		WHERE i.user_id = ? AND i.installation_status <> 'revoked' AND i.revoked_at IS NULL
		  AND e.grain = '` + grain + `' AND e.delete_at IS NULL
		  AND e.entity_kind = 'session'
		  AND e.bucket_start >= ? AND e.bucket_start <= ?`
	sessionArgs := []any{userID, fromMs, toMs}
	sessionQuery, sessionArgs = appendDim(sessionQuery, sessionArgs, "e.harness_id", agent, hasAgent)
	sessionQuery, sessionArgs = appendDim(sessionQuery, sessionArgs, "e.installation_id", inst, hasInst)
	if hasModel {
		fSQL, fArgs := exclusiveModelHarnessFilterEx(grain, "e.harness_id", hasAgent, hasInst, userID, fromMs, toMs, agent, inst, model)
		sessionQuery += fSQL
		sessionArgs = append(sessionArgs, fArgs...)
	}
	if err := s.db.QueryRowContext(ctx, sessionQuery, sessionArgs...).Scan(&mainSessions, &childSessions); err != nil && !errors.Is(err, sql.ErrNoRows) {
		return nil, fmt.Errorf("failed to query deduplicated session counts: %w", err)
	}

	// Costs grouped by currency.
	costQuery := `
		SELECT
			c.currency,
			CAST(COALESCE(SUM(c.reported_cost_units + c.estimated_cost_units), 0) AS CHAR),
			CAST(COALESCE(SUM(c.cost_known_count), 0) AS UNSIGNED),
			CAST(COALESCE(SUM(c.reported_request_count + c.estimated_request_count), 0) AS UNSIGNED),
			CAST(COALESCE(SUM(c.reported_request_count + c.estimated_request_count + c.unpriced_request_count), 0) AS UNSIGNED)
		FROM bound_telemetry_cost_metrics c`
	costArgs := []any{userID, fromMs, toMs}
	if hasModel {
		costQuery += ` JOIN telemetry_models tm ON tm.id = c.model_key`
	}
	costQuery += `
		WHERE c.user_id = ? AND c.grain = '` + grain + `' AND c.delete_at IS NULL
		  AND c.bucket_start >= ? AND c.bucket_start <= ?`
	costQuery, costArgs = appendDim(costQuery, costArgs, "c.harness_id", agent, hasAgent)
	costQuery, costArgs = appendDim(costQuery, costArgs, "c.installation_id", inst, hasInst)
	costQuery, costArgs = appendDim(costQuery, costArgs, "tm.model_id", model, hasModel)
	costQuery += ` GROUP BY c.currency ORDER BY c.currency`

	costRows, err := s.db.QueryContext(ctx, costQuery, costArgs...)
	if err != nil {
		return nil, fmt.Errorf("failed to query personal summary ex cost: %w", err)
	}
	defer costRows.Close()

	var estimatedCosts []domain.MetricCost
	var pricedRequestsTotal, totalRequestsTotal, costRecords int
	for costRows.Next() {
		var currency, costUnits string
		var costKnown, pricedRequests, totalRequests int
		if err := costRows.Scan(&currency, &costUnits, &costKnown, &pricedRequests, &totalRequests); err != nil {
			return nil, fmt.Errorf("failed to scan personal summary ex cost: %w", err)
		}
		metric, err := costMetricFromUnits(currency, costUnits, costKnown, pricedRequests, totalRequests)
		if err != nil {
			return nil, fmt.Errorf("failed to format personal summary ex cost: %w", err)
		}
		estimatedCosts = append(estimatedCosts, metric)
		pricedRequestsTotal += pricedRequests
		totalRequestsTotal += totalRequests
		costRecords += costKnown
	}
	if err := costRows.Err(); err != nil {
		return nil, err
	}

	totTokensStr := fmt.Sprintf("%d", totalTokens)
	codeLinesStr := fmt.Sprintf("%d", codeLines)
	ratioTokens := totalTokens
	if hasModel {
		exclusiveTokens, tokenErr := s.exclusiveModelTokensEx(ctx, userID, grain, fromMs, toMs, agent, hasAgent, inst, hasInst, model)
		if tokenErr != nil {
			return nil, tokenErr
		}
		ratioTokens = exclusiveTokens
	}
	var tokensPerCodeLineStr *string
	if codeLines > 0 {
		str := fmt.Sprintf("%.2f", float64(ratioTokens)/float64(codeLines))
		tokensPerCodeLineStr = &str
	}

	aggVer := uint32(2)
	if maxAggVerNull.Valid && maxAggVerNull.Int64 > 0 {
		aggVer = uint32(maxAggVerNull.Int64)
	}

	eligibleInput := int64(0)
	if eligibleInputNull.Valid {
		eligibleInput = eligibleInputNull.Int64
	}
	eligibleRead := int64(0)
	if eligibleReadNull.Valid {
		eligibleRead = eligibleReadNull.Int64
	}
	tpsOut := int64(0)
	if tpsEligibleOutNull.Valid {
		tpsOut = tpsEligibleOutNull.Int64
	}
	tpsDur := int64(0)
	if tpsEligibleDurNull.Valid {
		tpsDur = tpsEligibleDurNull.Int64
	}

	var inputMetric, outputMetric, durationMetric, messageMetric, userMessageMetric domain.MetricBigInt
	var cacheReadMetric, cacheWriteMetric, reasoningMetric *domain.MetricBigInt
	var cacheHitMetric domain.MetricDecimal
	tpsDists, _ := s.queryTPSDistributionsByKey(ctx, userID, grain, fromMs, toMs, "'*'", nil, false, agent, hasAgent, inst, hasInst, "", false, model, hasModel)
	tpsMetric := outputTPSMetricWithDist(tpsOut, tpsDur, tpsPairKnown, usageObserved, tpsDists["*"], true)

	if rowCount == 0 {
		zeroStr := "0"
		inputMetric = domain.MetricBigInt{Value: &zeroStr, Supported: true}
		outputMetric = domain.MetricBigInt{Value: &zeroStr, Supported: true}
		cacheReadMetric = bigIntPtr(0, true)
		cacheWriteMetric = bigIntPtr(0, true)
		reasoningMetric = bigIntPtr(0, true)
		cacheHitMetric = cacheHitRateMetric(0, 0, 0, 0, true)
		durationMetric = domain.MetricBigInt{Value: &zeroStr, Supported: true}
		messageMetric = domain.MetricBigInt{Value: &zeroStr, Supported: true}
		userMessageMetric = domain.MetricBigInt{Value: &zeroStr, Supported: true}
	} else {
		if inputTokensNull.Valid {
			sVal := fmt.Sprintf("%d", uint64(inputTokensNull.Int64))
			inputMetric = domain.MetricBigInt{Value: &sVal, Supported: true}
		}
		if outputTokensNull.Valid {
			sVal := fmt.Sprintf("%d", outputTokensNull.Int64)
			outputMetric = domain.MetricBigInt{Value: &sVal, Supported: true}
		}
		cacheReadMetric = bigIntPtr(cacheReadNull.Int64, cacheReadNull.Valid)
		cacheWriteMetric = bigIntPtr(cacheWriteNull.Int64, cacheWriteNull.Valid)
		reasoningMetric = bigIntPtr(reasoningNull.Int64, reasoningNull.Valid)
		cacheHitMetric = cacheHitRateMetric(eligibleInput, eligibleRead, cachePairKnown, usageObserved, true)
		if activeDurationNull.Valid {
			sVal := fmt.Sprintf("%d", activeDurationNull.Int64)
			durationMetric = domain.MetricBigInt{Value: &sVal, Supported: true}
		}
		if messageCountNull.Valid {
			sVal := fmt.Sprintf("%d", messageCountNull.Int64)
			messageMetric = domain.MetricBigInt{Value: &sVal, Supported: true}
		}
		if userMsgNull.Valid {
			sVal := fmt.Sprintf("%d", userMsgNull.Int64)
			userMessageMetric = domain.MetricBigInt{Value: &sVal, Supported: true}
		}
	}

	if messageRecords == 0 && (!messageCountNull.Valid || messageCountNull.Int64 == 0) {
		messageMetric = domain.MetricBigInt{Supported: false}
	}
	if messageRecords == 0 && (!userMsgNull.Valid || userMsgNull.Int64 == 0) {
		userMessageMetric = domain.MetricBigInt{Supported: false}
	}
	if durationRecords == 0 && (!activeDurationNull.Valid || activeDurationNull.Int64 == 0) {
		durationMetric = domain.MetricBigInt{Supported: false}
	}

	var rank, delta *int
	var percentile *float64
	var ownEntry *domain.LeaderboardEntry
	if u.AccountStatus == domain.AccountStatusActive && !hasInst {
		ownEntry, percentile, err = (&leaderboardStore{db: s.db}).liveOwnTokenEntry(ctx, userID, string(r.Key), time.Now())
		if err != nil {
			return nil, fmt.Errorf("query personal token rank: %w", err)
		}
		if ownEntry != nil {
			rank = &ownEntry.RankNo
			delta = ownEntry.RankDelta
		}
	}

	if (hasAgent || hasModel || hasInst) && !maxComputedAtNull.Valid {
		for _, table := range []string{"bound_telemetry_model_metrics", "bound_telemetry_harness_metrics"} {
			wm, wmErr := s.metricRangeWatermark(ctx, table, userID, grain, fromMs, toMs)
			if wmErr != nil {
				return nil, wmErr
			}
			maxNullTime(&maxComputedAtNull, wm)
			if maxComputedAtNull.Valid {
				break
			}
		}
	}

	var dataWatermarkAt *time.Time
	if maxComputedAtNull.Valid {
		tVal := maxComputedAtNull.Time
		dataWatermarkAt = &tVal
	}

	costMetric := scalarCostFromCurrencies(estimatedCosts, pricedRequestsTotal, totalRequestsTotal, costRecords)
	codeMetric := domain.MetricBigInt{Value: &codeLinesStr, Supported: codeRecords > 0 || codeLines > 0}
	if !codeMetric.Supported {
		codeMetric.Value = nil
	}

	return &domain.PersonalSummary{
		Range: r,
		Metrics: domain.PersonalSummaryMetrics{
			EstimatedCost:      costMetric,
			EstimatedCosts:     estimatedCosts,
			TotalTokens:        domain.MetricBigInt{Value: &totTokensStr, Supported: true},
			GeneratedCodeLines: codeMetric,
			TokensPerCodeLine:  domain.MetricDecimal{Value: tokensPerCodeLineStr, Supported: tokensPerCodeLineStr != nil},
			InputContextTokens: inputMetric,
			OutputTokens:       outputMetric,
			CacheReadTokens:    cacheReadMetric,
			CacheWriteTokens:   cacheWriteMetric,
			ReasoningTokens:    reasoningMetric,
			CacheHitRate:       cacheHitMetric,
			OutputTPS:          &tpsMetric,
			ActiveDurationMs:   durationMetric,
			MessageCount:       messageMetric,
			UserMessageCount:   userMessageMetric,
			SessionCount:       bigIntPtr(mainSessions, rowCount > 0 || mainSessions > 0),
			ChildSessionCount:  bigIntPtr(childSessions, rowCount > 0 || childSessions > 0),
			ModelRequestCount:  bigIntPtr(modelReqCount, rowCount > 0 || modelReqCount > 0),
			ToolCallCount:      bigIntPtr(toolCalls, harnessRows > 0 || toolCalls > 0),
			SkillUseCount:      bigIntPtr(skillUses, harnessRows > 0 || skillUses > 0),
			CodeAddedLines:     bigIntPtr(int64(codeAdded), codeRecords > 0 || codeAdded > 0),
			CodeRemovedLines:   bigIntPtr(int64(codeRemoved), codeRecords > 0 || codeRemoved > 0),
			CodeFileTouchCount: bigIntPtr(int64(codeFiles), codeRecords > 0 || codeFiles > 0),
		},
		Ranking: domain.PersonalSummaryRanking{
			Entry:      ownEntry,
			Visibility: u.LeaderboardVisibility,
			Rank:       rank,
			Delta:      delta,
			Percentile: percentile,
		},
		Sync: domain.PersonalSummarySync{
			LastCommittedAt:   dataWatermarkAt,
			PendingLocalCount: nil,
		},
		DataWatermarkAt:    dataWatermarkAt,
		AggregationVersion: aggVer,
	}, nil
}

// GetTokenTrendEx supports total, structure, by_model, and by_harness modes with
// per-point cacheHitRate, outputTps, and optional installationId filtering.
func (s *analyticsStore) GetTokenTrendEx(
	ctx context.Context,
	userID string,
	r domain.TimeRange,
	mode string,
	filter domain.AnalyticsFilter,
) (*domain.TrendResponse, error) {
	plan := planUTCAggregates(r)
	fromMs, toMs, err := dayGrainBucketRange(plan.fromDate, plan.toDate)
	if err != nil {
		return nil, err
	}

	grain := trendGranularityForRange(r.Key)
	dateSQL := telemetryMetricDateSQLPrefixed("m")
	switch grain {
	case "hour":
		fromMs = r.From.UnixMilli()
		toMs = r.To.UnixMilli()
		dateSQL = "DATE_FORMAT(CONVERT_TZ(FROM_UNIXTIME(m.bucket_start / 1000), '+00:00', '+08:00'), '%Y-%m-%d %H:00')"
	case "month":
		dateSQL = "DATE_FORMAT(CONVERT_TZ(FROM_UNIXTIME(m.bucket_start / 1000), '+00:00', '+08:00'), '%Y-%m')"
	}

	agent, hasAgent := dimensionID(filter.AgentID)
	provider, hasProvider := dimensionID(filter.ProviderID)
	model, hasModel := dimensionID(filter.ModelID)
	inst, hasInst := dimensionID(filter.InstallationID)

	if mode == "by_model" || mode == "by_harness" {
		return s.getStackedTokenTrend(ctx, userID, r, mode, grain, dateSQL, fromMs, toMs, filter, agent, hasAgent, provider, hasProvider, model, hasModel, inst, hasInst)
	}

	query := `
		SELECT ` + dateSQL + ` AS metric_date,
		       CAST(COALESCE(SUM(m.exact_token_total + m.derived_token_total), 0) AS UNSIGNED) AS total_tokens,
		       SUM(m.input_context_tokens) AS input_tokens,
		       SUM(m.output_tokens) AS output_tokens,
		       SUM(m.cache_read_tokens) AS cache_read_tokens,
		       SUM(m.cache_write_tokens) AS cache_write_tokens,
		       SUM(m.reasoning_tokens) AS reasoning_tokens,
		       SUM(m.cache_eligible_input_tokens),
		       SUM(m.cache_eligible_read_tokens),
		       CAST(COALESCE(SUM(m.cache_pair_known_count), 0) AS SIGNED),
		       CAST(COALESCE(SUM(m.usage_observed_count), 0) AS SIGNED),
		       SUM(m.tps_eligible_output_tokens),
		       SUM(m.tps_eligible_duration_ms),
		       CAST(COALESCE(SUM(m.tps_pair_known_count), 0) AS SIGNED),
		       FROM_UNIXTIME(MAX(m.updated_at) / 1000) AS max_computed_at,
		       MAX(m.metric_semantics_version) AS max_agg_ver
		FROM bound_telemetry_model_metrics m`
	args := []any{userID, fromMs, toMs}
	if hasProvider || hasModel {
		query += ` JOIN telemetry_models tm ON tm.id = m.model_key`
	}
	query += `
		WHERE m.user_id = ? AND m.grain = '` + grain + `' AND m.delete_at IS NULL
		  AND m.bucket_start >= ? AND m.bucket_start <= ?`
	query, args = appendDim(query, args, "m.harness_id", agent, hasAgent)
	query, args = appendDim(query, args, "m.installation_id", inst, hasInst)
	query, args = appendDim(query, args, "tm.provider_id", provider, hasProvider)
	query, args = appendDim(query, args, "tm.model_id", model, hasModel)
	query += ` GROUP BY metric_date ORDER BY metric_date ASC`

	rows, err := s.db.QueryContext(ctx, query, args...)
	if err != nil {
		return nil, fmt.Errorf("failed to query token trend ex: %w", err)
	}
	defer rows.Close()

	tpsDistsByDate, _ := s.queryTPSDistributionsByKey(ctx, userID, grain, fromMs, toMs, dateSQL, nil, false, agent, hasAgent, inst, hasInst, provider, hasProvider, model, hasModel)
	points := make([]domain.TrendPoint, 0)
	var maxComputedAtNull sql.NullTime
	var maxAggVerNull sql.NullInt64

	for rows.Next() {
		var dStr string
		var tot uint64
		var inpNull, outNull, crNull, cwNull, rsnNull sql.NullInt64
		var cEligIn, cEligRd, tpsEligOut, tpsEligDur sql.NullInt64
		var cPairKnown, usageObs, tpsPairKnown int64
		var compAtNull sql.NullTime
		var aggVerNull sql.NullInt64

		if err := rows.Scan(
			&dStr, &tot, &inpNull, &outNull, &crNull, &cwNull, &rsnNull,
			&cEligIn, &cEligRd, &cPairKnown, &usageObs,
			&tpsEligOut, &tpsEligDur, &tpsPairKnown,
			&compAtNull, &aggVerNull,
		); err != nil {
			return nil, fmt.Errorf("failed to scan token trend ex row: %w", err)
		}
		maxNullTime(&maxComputedAtNull, compAtNull)
		if aggVerNull.Valid && (!maxAggVerNull.Valid || aggVerNull.Int64 > maxAggVerNull.Int64) {
			maxAggVerNull = aggVerNull
		}

		cacheMetric := cacheHitRateMetric(cEligIn.Int64, cEligRd.Int64, cPairKnown, usageObs, true)
		tpsMetric := outputTPSMetricWithDist(tpsEligOut.Int64, tpsEligDur.Int64, tpsPairKnown, usageObs, tpsDistsByDate[dStr], true)

		pt := domain.TrendPoint{
			Date:         dStr,
			CacheHitRate: &cacheMetric,
			OutputTPS:    &tpsMetric,
		}
		if mode == "structure" {
			inpStr := fmt.Sprintf("%d", inpNull.Int64)
			outStr := fmt.Sprintf("%d", outNull.Int64)
			crStr := fmt.Sprintf("%d", crNull.Int64)
			cwStr := fmt.Sprintf("%d", cwNull.Int64)
			rsnStr := fmt.Sprintf("%d", rsnNull.Int64)
			totStr := fmt.Sprintf("%d", tot)
			pt.TokenTotal = &totStr
			pt.InputTokens = &inpStr
			pt.OutputTokens = &outStr
			pt.CacheReadTokens = &crStr
			pt.CacheWriteTokens = &cwStr
			pt.ReasoningTokens = &rsnStr
		} else {
			totStr := fmt.Sprintf("%d", tot)
			pt.TokenTotal = &totStr
		}
		points = append(points, pt)
	}
	if err := rows.Err(); err != nil {
		return nil, err
	}

	var dataWatermarkAt *time.Time
	if maxComputedAtNull.Valid {
		tVal := maxComputedAtNull.Time
		dataWatermarkAt = &tVal
	}
	aggVer := uint32(2)
	if maxAggVerNull.Valid && maxAggVerNull.Int64 > 0 {
		aggVer = uint32(maxAggVerNull.Int64)
	}

	return &domain.TrendResponse{
		Range:              r,
		Mode:               mode,
		AgentID:            filter.AgentID,
		ProviderID:         filter.ProviderID,
		ModelID:            filter.ModelID,
		InstallationID:     filter.InstallationID,
		Granularity:        grain,
		Points:             points,
		DataWatermarkAt:    dataWatermarkAt,
		AggregationVersion: aggVer,
	}, nil
}

func (s *analyticsStore) getStackedTokenTrend(
	ctx context.Context,
	userID string,
	r domain.TimeRange,
	mode, grain, dateSQL string,
	fromMs, toMs int64,
	filter domain.AnalyticsFilter,
	agent string, hasAgent bool,
	provider string, hasProvider bool,
	model string, hasModel bool,
	inst string, hasInst bool,
) (*domain.TrendResponse, error) {
	dimExpr := "m.harness_id"
	joinModels := hasProvider || hasModel
	if mode == "by_model" {
		dimExpr = "tm.model_id"
		joinModels = true
	}

	query := `
		SELECT ` + dateSQL + ` AS metric_date,
		       ` + dimExpr + ` AS dim_key,
		       CAST(COALESCE(SUM(m.exact_token_total + m.derived_token_total), 0) AS UNSIGNED) AS total_tokens,
		       SUM(m.cache_eligible_input_tokens),
		       SUM(m.cache_eligible_read_tokens),
		       CAST(COALESCE(SUM(m.cache_pair_known_count), 0) AS SIGNED),
		       CAST(COALESCE(SUM(m.usage_observed_count), 0) AS SIGNED),
		       SUM(m.tps_eligible_output_tokens),
		       SUM(m.tps_eligible_duration_ms),
		       CAST(COALESCE(SUM(m.tps_pair_known_count), 0) AS SIGNED),
		       FROM_UNIXTIME(MAX(m.updated_at) / 1000) AS max_computed_at
		FROM bound_telemetry_model_metrics m`
	args := []any{userID, fromMs, toMs}
	if joinModels {
		query += ` JOIN telemetry_models tm ON tm.id = m.model_key`
	}
	query += `
		WHERE m.user_id = ? AND m.grain = '` + grain + `' AND m.delete_at IS NULL
		  AND m.bucket_start >= ? AND m.bucket_start <= ?`
	query, args = appendDim(query, args, "m.harness_id", agent, hasAgent)
	query, args = appendDim(query, args, "m.installation_id", inst, hasInst)
	query, args = appendDim(query, args, "tm.provider_id", provider, hasProvider)
	query, args = appendDim(query, args, "tm.model_id", model, hasModel)
	query += ` GROUP BY metric_date, dim_key ORDER BY metric_date ASC`

	rows, err := s.db.QueryContext(ctx, query, args...)
	if err != nil {
		return nil, fmt.Errorf("failed to query stacked token trend: %w", err)
	}
	defer rows.Close()

	aliasConfig, err := modelalias.Read()
	if err != nil {
		aliasConfig = modelalias.Config{}
	}
	aliases := aliasConfig.Map()

	type dateAgg struct {
		total      uint64
		byKey      map[string]uint64
		cEligIn    int64
		cEligRd    int64
		cPair      int64
		obs        int64
		tpsOut     int64
		tpsDur     int64
		tpsPair    int64
	}
	byDate := make(map[string]*dateAgg)
	keyTotals := make(map[string]uint64)
	var maxComputedAtNull sql.NullTime

	for rows.Next() {
		var dStr, rawKey string
		var tot uint64
		var cIn, cRd, tpsOut, tpsDur sql.NullInt64
		var cPair, obs, tpsPair int64
		var compAt sql.NullTime
		if err := rows.Scan(&dStr, &rawKey, &tot, &cIn, &cRd, &cPair, &obs, &tpsOut, &tpsDur, &tpsPair, &compAt); err != nil {
			return nil, fmt.Errorf("failed to scan stacked trend row: %w", err)
		}
		maxNullTime(&maxComputedAtNull, compAt)
		key := rawKey
		if mode == "by_model" {
			key = foldKeyWithAliases(rawKey, aliases)
		}
		da := byDate[dStr]
		if da == nil {
			da = &dateAgg{byKey: make(map[string]uint64)}
			byDate[dStr] = da
		}
		da.total += tot
		da.byKey[key] += tot
		da.cEligIn += cIn.Int64
		da.cEligRd += cRd.Int64
		da.cPair += cPair
		da.obs += obs
		da.tpsOut += tpsOut.Int64
		da.tpsDur += tpsDur.Int64
		da.tpsPair += tpsPair
		keyTotals[key] += tot
	}
	if err := rows.Err(); err != nil {
		return nil, err
	}

	type kv struct {
		key string
		val uint64
	}
	ranked := make([]kv, 0, len(keyTotals))
	for k, v := range keyTotals {
		ranked = append(ranked, kv{k, v})
	}
	sort.Slice(ranked, func(i, j int) bool {
		if ranked[i].val == ranked[j].val {
			return ranked[i].key < ranked[j].key
		}
		return ranked[i].val > ranked[j].val
	})

	const maxSeries = 6
	topSet := make(map[string]bool, maxSeries)
	seriesKeys := make([]string, 0, maxSeries+1)
	hasOther := false
	for i, item := range ranked {
		if i < maxSeries {
			topSet[item.key] = true
			seriesKeys = append(seriesKeys, item.key)
		} else {
			hasOther = true
		}
	}
	if hasOther {
		seriesKeys = append(seriesKeys, "other")
	}

	dates := make([]string, 0, len(byDate))
	for d := range byDate {
		dates = append(dates, d)
	}
	sort.Strings(dates)

	tpsDistsByDate, _ := s.queryTPSDistributionsByKey(ctx, userID, grain, fromMs, toMs, dateSQL, nil, joinModels, agent, hasAgent, inst, hasInst, provider, hasProvider, model, hasModel)
	points := make([]domain.TrendPoint, 0, len(dates))
	for _, d := range dates {
		da := byDate[d]
		series := make(map[string]string, len(seriesKeys))
		var otherSum uint64
		for k, v := range da.byKey {
			if topSet[k] {
				series[k] = fmt.Sprintf("%d", v)
			} else {
				otherSum += v
			}
		}
		if otherSum > 0 {
			series["other"] = fmt.Sprintf("%d", otherSum)
		}
		totStr := fmt.Sprintf("%d", da.total)
		cacheMetric := cacheHitRateMetric(da.cEligIn, da.cEligRd, da.cPair, da.obs, true)
		tpsMetric := outputTPSMetricWithDist(da.tpsOut, da.tpsDur, da.tpsPair, da.obs, tpsDistsByDate[d], true)
		points = append(points, domain.TrendPoint{
			Date:         d,
			TokenTotal:   &totStr,
			CacheHitRate: &cacheMetric,
			OutputTPS:    &tpsMetric,
			Series:       series,
		})
	}

	var dataWatermarkAt *time.Time
	if maxComputedAtNull.Valid {
		tVal := maxComputedAtNull.Time
		dataWatermarkAt = &tVal
	}
	return &domain.TrendResponse{
		Range:              r,
		Mode:               mode,
		AgentID:            filter.AgentID,
		ProviderID:         filter.ProviderID,
		ModelID:            filter.ModelID,
		InstallationID:     filter.InstallationID,
		Granularity:        grain,
		SeriesKeys:         seriesKeys,
		Points:             points,
		DataWatermarkAt:    dataWatermarkAt,
		AggregationVersion: 2,
	}, nil
}

type richBreakdownRow struct {
	key             string
	label           string
	tokens          uint64
	inputTokens     uint64
	outputTokens    uint64
	cacheRead       uint64
	cacheWrite      uint64
	reasoning       uint64
	requests        uint64
	cacheEligInput  int64
	cacheEligRead   int64
	cachePairKnown  int64
	usageObserved   int64
	tpsEligOutput   int64
	tpsEligDuration int64
	tpsPairKnown    int64
	costs           []domain.MetricCost
}

func (s *analyticsStore) queryCostsByDimension(
	ctx context.Context,
	userID, grain string,
	fromMs, toMs int64,
	groupBy string, // "harness" or "model"
	agent string, hasAgent bool,
	inst string, hasInst bool,
	model string, hasModel bool,
) (map[string][]domain.MetricCost, error) {
	dimCol := "c.harness_id"
	joinModels := hasModel
	if groupBy == "model" {
		dimCol = "tm.model_id"
		joinModels = true
	}
	query := `
		SELECT ` + dimCol + `,
		       c.currency,
		       CAST(COALESCE(SUM(c.reported_cost_units + c.estimated_cost_units), 0) AS CHAR),
		       CAST(COALESCE(SUM(c.cost_known_count), 0) AS UNSIGNED),
		       CAST(COALESCE(SUM(c.reported_request_count + c.estimated_request_count), 0) AS UNSIGNED),
		       CAST(COALESCE(SUM(c.reported_request_count + c.estimated_request_count + c.unpriced_request_count), 0) AS UNSIGNED)
		FROM bound_telemetry_cost_metrics c`
	args := []any{userID, fromMs, toMs}
	if joinModels {
		query += ` JOIN telemetry_models tm ON tm.id = c.model_key`
	}
	query += `
		WHERE c.user_id = ? AND c.grain = '` + grain + `' AND c.delete_at IS NULL
		  AND c.bucket_start >= ? AND c.bucket_start <= ?`
	query, args = appendDim(query, args, "c.harness_id", agent, hasAgent)
	query, args = appendDim(query, args, "c.installation_id", inst, hasInst)
	query, args = appendDim(query, args, "tm.model_id", model, hasModel)
	query += ` GROUP BY ` + dimCol + `, c.currency ORDER BY ` + dimCol + `, c.currency`

	rows, err := s.db.QueryContext(ctx, query, args...)
	if err != nil {
		return nil, err
	}
	defer rows.Close()

	out := make(map[string][]domain.MetricCost)
	for rows.Next() {
		var dimKey, currency, units string
		var known, priced, total int
		if err := rows.Scan(&dimKey, &currency, &units, &known, &priced, &total); err != nil {
			return nil, err
		}
		m, err := costMetricFromUnits(currency, units, known, priced, total)
		if err != nil {
			continue
		}
		if m.Supported {
			out[dimKey] = append(out[dimKey], m)
		}
	}
	return out, rows.Err()
}

func (s *analyticsStore) GetAgentBreakdownEx(
	ctx context.Context,
	userID string,
	r domain.TimeRange,
	filter domain.AnalyticsFilter,
) (*domain.BreakdownResponse, error) {
	grain, fromMs, toMs, err := analyticsMetricBucketRange(r)
	if err != nil {
		return nil, err
	}
	agent, hasAgent := dimensionID(filter.AgentID)
	model, hasModel := dimensionID(filter.ModelID)
	inst, hasInst := dimensionID(filter.InstallationID)

	query := `
		SELECT m.harness_id,
		       CAST(COALESCE(SUM(m.exact_token_total + m.derived_token_total), 0) AS UNSIGNED),
		       CAST(COALESCE(SUM(m.input_context_tokens), 0) AS UNSIGNED),
		       CAST(COALESCE(SUM(m.output_tokens), 0) AS UNSIGNED),
		       CAST(COALESCE(SUM(m.cache_read_tokens), 0) AS UNSIGNED),
		       CAST(COALESCE(SUM(m.cache_write_tokens), 0) AS UNSIGNED),
		       CAST(COALESCE(SUM(m.reasoning_tokens), 0) AS UNSIGNED),
		       CAST(COALESCE(SUM(m.model_request_count), 0) AS UNSIGNED),
		       CAST(COALESCE(SUM(m.cache_eligible_input_tokens), 0) AS SIGNED),
		       CAST(COALESCE(SUM(m.cache_eligible_read_tokens), 0) AS SIGNED),
		       CAST(COALESCE(SUM(m.cache_pair_known_count), 0) AS SIGNED),
		       CAST(COALESCE(SUM(m.usage_observed_count), 0) AS SIGNED),
		       CAST(COALESCE(SUM(m.tps_eligible_output_tokens), 0) AS SIGNED),
		       CAST(COALESCE(SUM(m.tps_eligible_duration_ms), 0) AS SIGNED),
		       CAST(COALESCE(SUM(m.tps_pair_known_count), 0) AS SIGNED),
		       FROM_UNIXTIME(MAX(m.updated_at) / 1000)
		FROM bound_telemetry_model_metrics m`
	args := []any{userID, fromMs, toMs}
	if hasModel {
		query += ` JOIN telemetry_models tm ON tm.id = m.model_key`
	}
	query += `
		WHERE m.user_id = ? AND m.grain = '` + grain + `' AND m.delete_at IS NULL
		  AND m.bucket_start >= ? AND m.bucket_start <= ?`
	query, args = appendDim(query, args, "m.harness_id", agent, hasAgent)
	query, args = appendDim(query, args, "m.installation_id", inst, hasInst)
	query, args = appendDim(query, args, "tm.model_id", model, hasModel)
	query += ` GROUP BY m.harness_id ORDER BY 2 DESC`

	rows, err := s.db.QueryContext(ctx, query, args...)
	if err != nil {
		return nil, fmt.Errorf("failed to query agent breakdown ex: %w", err)
	}
	defer rows.Close()

	var raw []richBreakdownRow
	var sumTokens uint64
	var maxComputedAtNull sql.NullTime
	for rows.Next() {
		var it richBreakdownRow
		var compAt sql.NullTime
		if err := rows.Scan(
			&it.key, &it.tokens, &it.inputTokens, &it.outputTokens,
			&it.cacheRead, &it.cacheWrite, &it.reasoning, &it.requests,
			&it.cacheEligInput, &it.cacheEligRead, &it.cachePairKnown, &it.usageObserved,
			&it.tpsEligOutput, &it.tpsEligDuration, &it.tpsPairKnown, &compAt,
		); err != nil {
			return nil, fmt.Errorf("failed to scan agent breakdown ex: %w", err)
		}
		it.label = agentDisplayName(it.key)
		maxNullTime(&maxComputedAtNull, compAt)
		raw = append(raw, it)
		sumTokens += it.tokens
	}
	if err := rows.Err(); err != nil {
		return nil, err
	}

	costsByAgent, _ := s.queryCostsByDimension(ctx, userID, grain, fromMs, toMs, "harness", agent, hasAgent, inst, hasInst, model, hasModel)
	tpsByAgent, _ := s.queryTPSDistributionsByKey(ctx, userID, grain, fromMs, toMs, "m.harness_id", nil, false, agent, hasAgent, inst, hasInst, "", false, model, hasModel)
	items := make([]domain.BreakdownItem, 0, len(raw))
	for _, it := range raw {
		pct := 0.0
		if sumTokens > 0 {
			pct = math.Round(float64(it.tokens)*1000.0/float64(sumTokens)) / 10.0
		}
		cacheM := cacheHitRateMetric(it.cacheEligInput, it.cacheEligRead, it.cachePairKnown, it.usageObserved, true)
		tpsM := outputTPSMetricWithDist(it.tpsEligOutput, it.tpsEligDuration, it.tpsPairKnown, it.usageObserved, tpsByAgent[it.key], true)
		items = append(items, domain.BreakdownItem{
			Key:              it.key,
			Label:            it.label,
			TokenTotal:       fmt.Sprintf("%d", it.tokens),
			Percentage:       pct,
			InputTokens:      u64StrPtr(it.inputTokens),
			OutputTokens:     u64StrPtr(it.outputTokens),
			CacheReadTokens:  u64StrPtr(it.cacheRead),
			CacheWriteTokens: u64StrPtr(it.cacheWrite),
			ReasoningTokens:  u64StrPtr(it.reasoning),
			RequestCount:     u64StrPtr(it.requests),
			CacheHitRate:     &cacheM,
			OutputTPS:        &tpsM,
			EstimatedCosts:   costsByAgent[it.key],
		})
	}

	var dataWatermarkAt *time.Time
	if maxComputedAtNull.Valid {
		tVal := maxComputedAtNull.Time
		dataWatermarkAt = &tVal
	}
	return &domain.BreakdownResponse{
		Range:              r,
		Items:              items,
		DataWatermarkAt:    dataWatermarkAt,
		AggregationVersion: 2,
	}, nil
}

func (s *analyticsStore) GetModelBreakdownEx(
	ctx context.Context,
	userID string,
	r domain.TimeRange,
	filter domain.AnalyticsFilter,
) (*domain.BreakdownResponse, error) {
	grain, fromMs, toMs, err := analyticsMetricBucketRange(r)
	if err != nil {
		return nil, err
	}
	agent, hasAgent := dimensionID(filter.AgentID)
	inst, hasInst := dimensionID(filter.InstallationID)

	query := `
		SELECT tm.model_id,
		       CAST(COALESCE(SUM(m.exact_token_total + m.derived_token_total), 0) AS UNSIGNED),
		       CAST(COALESCE(SUM(m.input_context_tokens), 0) AS UNSIGNED),
		       CAST(COALESCE(SUM(m.output_tokens), 0) AS UNSIGNED),
		       CAST(COALESCE(SUM(m.cache_read_tokens), 0) AS UNSIGNED),
		       CAST(COALESCE(SUM(m.cache_write_tokens), 0) AS UNSIGNED),
		       CAST(COALESCE(SUM(m.reasoning_tokens), 0) AS UNSIGNED),
		       CAST(COALESCE(SUM(m.model_request_count), 0) AS UNSIGNED),
		       CAST(COALESCE(SUM(m.cache_eligible_input_tokens), 0) AS SIGNED),
		       CAST(COALESCE(SUM(m.cache_eligible_read_tokens), 0) AS SIGNED),
		       CAST(COALESCE(SUM(m.cache_pair_known_count), 0) AS SIGNED),
		       CAST(COALESCE(SUM(m.usage_observed_count), 0) AS SIGNED),
		       CAST(COALESCE(SUM(m.tps_eligible_output_tokens), 0) AS SIGNED),
		       CAST(COALESCE(SUM(m.tps_eligible_duration_ms), 0) AS SIGNED),
		       CAST(COALESCE(SUM(m.tps_pair_known_count), 0) AS SIGNED),
		       FROM_UNIXTIME(MAX(m.updated_at) / 1000)
		FROM bound_telemetry_model_metrics m
		JOIN telemetry_models tm ON tm.id = m.model_key
		WHERE m.user_id = ? AND m.grain = '` + grain + `' AND m.delete_at IS NULL
		  AND m.bucket_start >= ? AND m.bucket_start <= ?`
	args := []any{userID, fromMs, toMs}
	query, args = appendDim(query, args, "m.harness_id", agent, hasAgent)
	query, args = appendDim(query, args, "m.installation_id", inst, hasInst)
	query += ` GROUP BY tm.model_id ORDER BY 2 DESC`

	rows, err := s.db.QueryContext(ctx, query, args...)
	if err != nil {
		return nil, fmt.Errorf("failed to query model breakdown ex: %w", err)
	}
	defer rows.Close()

	aliasConfig, err := modelalias.Read()
	if err != nil {
		aliasConfig = modelalias.Config{}
	}
	aliases := aliasConfig.Map()

	type foldedModel struct {
		variants map[string]uint64
		agg      richBreakdownRow
	}
	folded := make(map[string]*foldedModel)
	var sumTokens uint64
	var maxComputedAtNull sql.NullTime

	for rows.Next() {
		var it richBreakdownRow
		var compAt sql.NullTime
		if err := rows.Scan(
			&it.key, &it.tokens, &it.inputTokens, &it.outputTokens,
			&it.cacheRead, &it.cacheWrite, &it.reasoning, &it.requests,
			&it.cacheEligInput, &it.cacheEligRead, &it.cachePairKnown, &it.usageObserved,
			&it.tpsEligOutput, &it.tpsEligDuration, &it.tpsPairKnown, &compAt,
		); err != nil {
			return nil, fmt.Errorf("failed to scan model breakdown ex: %w", err)
		}
		maxNullTime(&maxComputedAtNull, compAt)
		sumTokens += it.tokens

		base := foldKeyWithAliases(it.key, aliases)
		fm := folded[base]
		if fm == nil {
			fm = &foldedModel{variants: make(map[string]uint64)}
			folded[base] = fm
		}
		fm.variants[it.key] += it.tokens
		fm.agg.tokens += it.tokens
		fm.agg.inputTokens += it.inputTokens
		fm.agg.outputTokens += it.outputTokens
		fm.agg.cacheRead += it.cacheRead
		fm.agg.cacheWrite += it.cacheWrite
		fm.agg.reasoning += it.reasoning
		fm.agg.requests += it.requests
		fm.agg.cacheEligInput += it.cacheEligInput
		fm.agg.cacheEligRead += it.cacheEligRead
		fm.agg.cachePairKnown += it.cachePairKnown
		fm.agg.usageObserved += it.usageObserved
		fm.agg.tpsEligOutput += it.tpsEligOutput
		fm.agg.tpsEligDuration += it.tpsEligDuration
		fm.agg.tpsPairKnown += it.tpsPairKnown
	}
	if err := rows.Err(); err != nil {
		return nil, err
	}

	rawCosts, _ := s.queryCostsByDimension(ctx, userID, grain, fromMs, toMs, "model", agent, hasAgent, inst, hasInst, "", false)
	// Group raw model costs by folded base key so display rows carry costs.
	costsByBase := make(map[string][]domain.MetricCost)
	for rawModelID, list := range rawCosts {
		base := foldKeyWithAliases(rawModelID, aliases)
		costsByBase[base] = append(costsByBase[base], list...)
	}
	rawTPSByModel, _ := s.queryTPSDistributionsByKey(ctx, userID, grain, fromMs, toMs, "tm.model_id", nil, true, agent, hasAgent, inst, hasInst, "", false, "", false)
	tpsByBase := make(map[string]*domain.TPSDistribution)
	for rawModelID, dist := range rawTPSByModel {
		base := foldKeyWithAliases(rawModelID, aliases)
		acc := tpsByBase[base]
		if acc == nil {
			acc = &domain.TPSDistribution{}
			tpsByBase[base] = acc
		}
		acc.Merge(dist, 1)
	}

	type modelRowWithBase struct {
		base string
		row  richBreakdownRow
	}
	list := make([]modelRowWithBase, 0, len(folded))
	for base, fm := range folded {
		dominant := ""
		for modelID, tokens := range fm.variants {
			if dominant == "" || tokens > fm.variants[dominant] ||
				(tokens == fm.variants[dominant] && modelID < dominant) {
				dominant = modelID
			}
		}
		if to, ok := aliasModelKey(dominant, aliases); ok {
			dominant = to
		} else if strings.Contains(strings.ToLower(dominant), "/models/") {
			dominant = baseModelKey(dominant)
		}
		row := fm.agg
		row.key = dominant
		row.label = dominant
		row.costs = costsByBase[base]
		list = append(list, modelRowWithBase{base: base, row: row})
	}
	sort.Slice(list, func(i, j int) bool {
		if list[i].row.tokens == list[j].row.tokens {
			return list[i].row.key < list[j].row.key
		}
		return list[i].row.tokens > list[j].row.tokens
	})

	items := make([]domain.BreakdownItem, 0, len(list))
	for _, entry := range list {
		it := entry.row
		pct := 0.0
		if sumTokens > 0 {
			pct = math.Round(float64(it.tokens)*1000.0/float64(sumTokens)) / 10.0
		}
		cacheM := cacheHitRateMetric(it.cacheEligInput, it.cacheEligRead, it.cachePairKnown, it.usageObserved, true)
		tpsM := outputTPSMetricWithDist(it.tpsEligOutput, it.tpsEligDuration, it.tpsPairKnown, it.usageObserved, tpsByBase[entry.base], true)
		items = append(items, domain.BreakdownItem{
			Key:              it.key,
			Label:            it.label,
			TokenTotal:       fmt.Sprintf("%d", it.tokens),
			Percentage:       pct,
			InputTokens:      u64StrPtr(it.inputTokens),
			OutputTokens:     u64StrPtr(it.outputTokens),
			CacheReadTokens:  u64StrPtr(it.cacheRead),
			CacheWriteTokens: u64StrPtr(it.cacheWrite),
			ReasoningTokens:  u64StrPtr(it.reasoning),
			RequestCount:     u64StrPtr(it.requests),
			CacheHitRate:     &cacheM,
			OutputTPS:        &tpsM,
			EstimatedCosts:   it.costs,
		})
	}

	var dataWatermarkAt *time.Time
	if maxComputedAtNull.Valid {
		tVal := maxComputedAtNull.Time
		dataWatermarkAt = &tVal
	}
	return &domain.BreakdownResponse{
		Range:              r,
		Items:              items,
		DataWatermarkAt:    dataWatermarkAt,
		AggregationVersion: 2,
	}, nil
}

func (s *analyticsStore) GetSkillRankingEx(
	ctx context.Context,
	userID string,
	r domain.TimeRange,
	filter domain.AnalyticsFilter,
) (*domain.SkillsResponse, error) {
	grain, fromMs, toMs, err := analyticsMetricBucketRange(r)
	if err != nil {
		return nil, err
	}
	activeDaysSQL := "COUNT(DISTINCT m.bucket_start)"
	if grain == domain.TelemetryGrainHour {
		activeDaysSQL = "COUNT(DISTINCT DATE_FORMAT(CONVERT_TZ(FROM_UNIXTIME(m.bucket_start / 1000), '+00:00', '+08:00'), '%Y-%m-%d'))"
	}
	agent, hasAgent := dimensionID(filter.AgentID)
	inst, hasInst := dimensionID(filter.InstallationID)

	query := `
		SELECT
			HEX(s.skill_key) AS skill_hex,
			COALESCE(s.public_name, '') AS skill_public_name,
			SUM(m.use_count) AS total_use_count,
			` + activeDaysSQL + ` AS active_days,
			SUM(m.success_count) AS total_success,
			SUM(m.failure_count) AS total_failure,
			FROM_UNIXTIME(MAX(m.updated_at) / 1000) AS max_computed_at,
			MAX(m.metric_semantics_version) AS max_agg_ver
		FROM bound_telemetry_skill_metrics m
		JOIN telemetry_skills s ON s.id = m.skill_id
		WHERE m.user_id = ? AND m.grain = '` + grain + `' AND m.delete_at IS NULL
		  AND m.bucket_start >= ? AND m.bucket_start <= ?`
	args := []any{userID, fromMs, toMs}
	query, args = appendDim(query, args, "m.harness_id", agent, hasAgent)
	query, args = appendDim(query, args, "m.installation_id", inst, hasInst)
	query += ` GROUP BY s.skill_key, s.public_name ORDER BY total_use_count DESC`

	rows, err := s.db.QueryContext(ctx, query, args...)
	if err != nil {
		return nil, fmt.Errorf("failed to query skill ranking ex: %w", err)
	}
	defer rows.Close()

	skills := make([]domain.SkillItem, 0)
	var maxComputedAtNull sql.NullTime
	var maxAggVerNull sql.NullInt64
	for rows.Next() {
		var skillHex, skillPubName string
		var useCount, activeDays, successCount, failureCount uint64
		var compAtNull sql.NullTime
		var aggVerNull sql.NullInt64
		if err := rows.Scan(&skillHex, &skillPubName, &useCount, &activeDays, &successCount, &failureCount, &compAtNull, &aggVerNull); err != nil {
			return nil, fmt.Errorf("failed to scan skill ranking ex: %w", err)
		}
		maxNullTime(&maxComputedAtNull, compAtNull)
		if aggVerNull.Valid && (!maxAggVerNull.Valid || aggVerNull.Int64 > maxAggVerNull.Int64) {
			maxAggVerNull = aggVerNull
		}
		skillID := "skl_" + strings.ToLower(skillHex)
		if len(skillHex) >= 8 {
			skillID = "skl_" + strings.ToLower(skillHex[:8])
		}
		displayName := skillPubName
		if displayName == "" {
			displayName = "Private Skill"
		}
		var successRate *float64
		if (successCount + failureCount) > 0 {
			sr := math.Round(float64(successCount)*1000.0/float64(successCount+failureCount)) / 1000.0
			successRate = &sr
		}
		skills = append(skills, domain.SkillItem{
			SkillID:         skillID,
			SkillPublicName: displayName,
			UseCount:        fmt.Sprintf("%d", useCount),
			ActiveDays:      int(activeDays),
			SuccessRate:     successRate,
		})
	}
	if err := rows.Err(); err != nil {
		return nil, err
	}

	var dataWatermarkAt *time.Time
	if maxComputedAtNull.Valid {
		tVal := maxComputedAtNull.Time
		dataWatermarkAt = &tVal
	}
	aggVer := uint32(2)
	if maxAggVerNull.Valid && maxAggVerNull.Int64 > 0 {
		aggVer = uint32(maxAggVerNull.Int64)
	}
	return &domain.SkillsResponse{
		Range:              r,
		Skills:             skills,
		DataWatermarkAt:    dataWatermarkAt,
		AggregationVersion: aggVer,
	}, nil
}

func (s *analyticsStore) GetActivityCalendarEx(
	ctx context.Context,
	userID string,
	r domain.TimeRange,
	filter domain.AnalyticsFilter,
) (*domain.CalendarResponse, error) {
	inst, hasInst := dimensionID(filter.InstallationID)
	agent, hasAgent := dimensionID(filter.AgentID)
	if !hasInst && !hasAgent {
		return s.GetActivityCalendar(ctx, userID, r)
	}
	plan := planUTCAggregates(r)
	fromMs, toMs, err := dayGrainBucketRange(plan.fromDate, plan.toDate)
	if err != nil {
		return nil, err
	}
	query := `
		SELECT ` + telemetryMetricDateSQL + ` AS metric_date,
		       CAST(COALESCE(SUM(exact_token_total + derived_token_total), 0) AS UNSIGNED) AS total_tokens,
		       ` + telemetryWatermarkSQL + ` AS max_computed_at
		FROM bound_telemetry_model_metrics
		WHERE user_id = ? AND grain = 'day' AND delete_at IS NULL
		  AND bucket_start >= ? AND bucket_start <= ?`
	args := []any{userID, fromMs, toMs}
	query, args = appendDim(query, args, "harness_id", agent, hasAgent)
	query, args = appendDim(query, args, "installation_id", inst, hasInst)
	query += ` GROUP BY metric_date ORDER BY metric_date ASC`

	rows, err := s.db.QueryContext(ctx, query, args...)
	if err != nil {
		return nil, fmt.Errorf("failed to query activity calendar ex: %w", err)
	}
	defer rows.Close()

	dayTokenMap := make(map[string]uint64)
	var maxComputedAtNull sql.NullTime
	for rows.Next() {
		var dStr string
		var tokens uint64
		var compAt sql.NullTime
		if err := rows.Scan(&dStr, &tokens, &compAt); err != nil {
			return nil, err
		}
		maxNullTime(&maxComputedAtNull, compAt)
		dayTokenMap[dStr] = tokens
	}
	if err := rows.Err(); err != nil {
		return nil, err
	}

	loc := plan.loc
	localFrom, localTo := r.From.In(loc), r.To.In(loc)
	startDay := time.Date(localFrom.Year(), localFrom.Month(), localFrom.Day(), 0, 0, 0, 0, loc)
	endDay := time.Date(localTo.Year(), localTo.Month(), localTo.Day(), 0, 0, 0, 0, loc)

	var days []domain.CalendarDay
	totalActiveDays := 0
	for curr := startDay; !curr.After(endDay); curr = curr.AddDate(0, 0, 1) {
		dateStr := curr.Format("2006-01-02")
		tokens := dayTokenMap[dateStr]
		active := tokens > 0
		level := 0
		if active {
			totalActiveDays++
			switch {
			case tokens < 1_000_000:
				level = 1
			case tokens < 5_000_000:
				level = 2
			case tokens < 20_000_000:
				level = 3
			default:
				level = 4
			}
		}
		days = append(days, domain.CalendarDay{
			Date:       dateStr,
			Active:     active,
			Level:      level,
			TokenTotal: fmt.Sprintf("%d", tokens),
		})
	}

	longestStreak, currRunningStreak := 0, 0
	for _, day := range days {
		if day.Active {
			currRunningStreak++
			if currRunningStreak > longestStreak {
				longestStreak = currRunningStreak
			}
		} else {
			currRunningStreak = 0
		}
	}
	currentStreak := 0
	i := len(days) - 1
	if i >= 0 && !days[i].Active {
		i--
	}
	for ; i >= 0; i-- {
		if days[i].Active {
			currentStreak++
		} else {
			break
		}
	}

	var dataWatermarkAt *time.Time
	if maxComputedAtNull.Valid {
		tVal := maxComputedAtNull.Time
		dataWatermarkAt = &tVal
	}
	return &domain.CalendarResponse{
		Days:               days,
		CurrentStreak:      currentStreak,
		LongestStreak:      longestStreak,
		TotalActiveDays:    totalActiveDays,
		DataWatermarkAt:    dataWatermarkAt,
		AggregationVersion: 2,
	}, nil
}

// GetHourlyDistribution aggregates hour-grain model metrics into 24 local hours (0..23)
// and computes Peak Hour plus per-hour cacheHitRate and outputTps.
func (s *analyticsStore) GetHourlyDistribution(
	ctx context.Context,
	userID string,
	r domain.TimeRange,
	filter domain.AnalyticsFilter,
	tzOffsetMinutes int,
) (*domain.HourlyDistributionResponse, error) {
	if tzOffsetMinutes < -720 || tzOffsetMinutes > 840 {
		tzOffsetMinutes = 480 // Default UTC+8
	}
	fromMs := r.From.UnixMilli()
	toMs := r.To.UnixMilli()
	agent, hasAgent := dimensionID(filter.AgentID)
	model, hasModel := dimensionID(filter.ModelID)
	inst, hasInst := dimensionID(filter.InstallationID)

	query := `
		SELECT MOD(FLOOR((m.bucket_start / 60000 + ?) / 60), 24) AS local_hour,
		       CAST(COALESCE(SUM(m.exact_token_total + m.derived_token_total), 0) AS UNSIGNED),
		       CAST(COALESCE(SUM(m.output_tokens), 0) AS UNSIGNED),
		       CAST(COALESCE(SUM(m.cache_read_tokens), 0) AS UNSIGNED),
		       CAST(COALESCE(SUM(m.model_request_count), 0) AS UNSIGNED),
		       CAST(COALESCE(SUM(m.cache_eligible_input_tokens), 0) AS SIGNED),
		       CAST(COALESCE(SUM(m.cache_eligible_read_tokens), 0) AS SIGNED),
		       CAST(COALESCE(SUM(m.cache_pair_known_count), 0) AS SIGNED),
		       CAST(COALESCE(SUM(m.usage_observed_count), 0) AS SIGNED),
		       CAST(COALESCE(SUM(m.tps_eligible_output_tokens), 0) AS SIGNED),
		       CAST(COALESCE(SUM(m.tps_eligible_duration_ms), 0) AS SIGNED),
		       CAST(COALESCE(SUM(m.tps_pair_known_count), 0) AS SIGNED),
		       FROM_UNIXTIME(MAX(m.updated_at) / 1000)
		FROM bound_telemetry_model_metrics m`
	args := []any{tzOffsetMinutes, userID, fromMs, toMs}
	if hasModel {
		query += ` JOIN telemetry_models tm ON tm.id = m.model_key`
	}
	query += `
		WHERE m.user_id = ? AND m.grain = 'hour' AND m.delete_at IS NULL
		  AND m.bucket_start >= ? AND m.bucket_start <= ?`
	query, args = appendDim(query, args, "m.harness_id", agent, hasAgent)
	query, args = appendDim(query, args, "m.installation_id", inst, hasInst)
	query, args = appendDim(query, args, "tm.model_id", model, hasModel)
	query += ` GROUP BY local_hour ORDER BY local_hour ASC`

	rows, err := s.db.QueryContext(ctx, query, args...)
	if err != nil {
		return nil, fmt.Errorf("failed to query hourly distribution: %w", err)
	}
	defer rows.Close()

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

	tpsByHour, _ := s.queryTPSDistributionsByKey(
		ctx, userID, "hour", fromMs, toMs,
		"CAST(CAST(MOD(FLOOR((m.bucket_start / 60000 + ?) / 60), 24) AS SIGNED) AS CHAR)",
		[]any{tzOffsetMinutes}, false, agent, hasAgent, inst, hasInst, "", false, model, hasModel,
	)
	var peakHour *int
	var peakTokens uint64
	var maxComputedAtNull sql.NullTime
	for rows.Next() {
		var h int
		var tokens, outTok, cacheRd, reqs uint64
		var cIn, cRd, cPair, obs, tpsOut, tpsDur, tpsPair int64
		var compAt sql.NullTime
		if err := rows.Scan(&h, &tokens, &outTok, &cacheRd, &reqs, &cIn, &cRd, &cPair, &obs, &tpsOut, &tpsDur, &tpsPair, &compAt); err != nil {
			return nil, fmt.Errorf("failed to scan hourly distribution row: %w", err)
		}
		h = ((h % 24) + 24) % 24
		maxNullTime(&maxComputedAtNull, compAt)
		cacheM := cacheHitRateMetric(cIn, cRd, cPair, obs, true)
		tpsM := outputTPSMetricWithDist(tpsOut, tpsDur, tpsPair, obs, tpsByHour[fmt.Sprintf("%d", h)], true)
		hours[h] = domain.HourlyBucket{
			Hour:            h,
			TokenTotal:      fmt.Sprintf("%d", tokens),
			OutputTokens:    fmt.Sprintf("%d", outTok),
			CacheReadTokens: fmt.Sprintf("%d", cacheRd),
			RequestCount:    fmt.Sprintf("%d", reqs),
			CacheHitRate:    &cacheM,
			OutputTPS:       &tpsM,
		}
		if tokens > peakTokens {
			peakTokens = tokens
			hp := h
			peakHour = &hp
		}
	}
	if err := rows.Err(); err != nil {
		return nil, err
	}

	var dataWatermarkAt *time.Time
	if maxComputedAtNull.Valid {
		tVal := maxComputedAtNull.Time
		dataWatermarkAt = &tVal
	}
	return &domain.HourlyDistributionResponse{
		Range:                 r,
		TimezoneOffsetMinutes: tzOffsetMinutes,
		PeakHour:              peakHour,
		Hours:                 hours,
		DataWatermarkAt:       dataWatermarkAt,
		AggregationVersion:    2,
	}, nil
}

func (s *analyticsStore) GetFilterOptionsEx(ctx context.Context, userID string, r *domain.TimeRange) (*domain.FilterOptions, error) {
	var opts *domain.FilterOptions
	var err error
	if r == nil {
		opts, err = s.GetFilterOptions(ctx, userID)
	} else {
		opts, err = s.GetFilterOptionsInRange(ctx, userID, *r)
	}
	if err != nil {
		return nil, err
	}
	devices, err := (&deviceStore{db: s.db}).ListInstallations(ctx, userID)
	if err == nil {
		filterDevices := make([]domain.FilterDevice, 0, len(devices))
		for _, d := range devices {
			if d.InstallationStatus == domain.InstallationStatusRevoked {
				continue
			}
			filterDevices = append(filterDevices, domain.FilterDevice{
				InstallationID: d.InstallationID,
				DeviceName:     d.DeviceName,
				OSType:         d.OSType,
				LastSeenAt:     d.LastSeenAt,
			})
		}
		opts.Devices = filterDevices
	}
	return opts, nil
}
