-- Streaming TPS distribution histogram & TTFT summary on telemetry_model_metrics.
-- Dedicated business JSON column (not in `extra`) for additive percentile (P50 / Mean / P99) merges.

ALTER TABLE telemetry_model_metrics
  ADD COLUMN tps_distribution_json
    JSON NULL
    COMMENT '流式解码 TPS 分布与首字延迟聚合 JSON：{bins:{binIdx:count},sumX10:uint,count:uint,ttftSumMs?:uint,ttftCount?:uint}；binIdx 为 60 档速度桶索引（0..59，单位 tok/s），sumX10 为等权样本 TPS×10 之和；无有效流式样本时为 NULL'
    AFTER tps_pair_known_count;

CREATE OR REPLACE VIEW bound_telemetry_model_metrics AS
SELECT m.*, i.user_id
FROM telemetry_model_metrics m
JOIN installations i ON i.installation_id = m.installation_id
WHERE i.installation_status <> 'revoked'
  AND i.revoked_at IS NULL;
