-- NexAgent x TokenDance unification: nex_user_id on users, Linux installations,
-- paired TPS columns on telemetry_model_metrics, and cloud quota snapshots.

ALTER TABLE users
  ADD COLUMN nex_user_id
    VARCHAR(64) CHARACTER SET ascii COLLATE ascii_bin NULL
    COMMENT 'nex_user 统一用户中心主体 ID（userId）；未完成历史关联前为 NULL，关联后全局唯一'
    AFTER user_id,
  ADD UNIQUE KEY uk_users_nex_user_id (nex_user_id);

ALTER TABLE installations
  DROP CHECK chk_installations_os,
  ADD CONSTRAINT chk_installations_os
    CHECK (os_type IN ('windows', 'macos', 'linux'));

ALTER TABLE telemetry_model_metrics
  ADD COLUMN tps_eligible_output_tokens
    BIGINT UNSIGNED NOT NULL DEFAULT 0
    COMMENT '配对可计算 TPS 的输出 Token 总量（仅统计同时具备正生成耗时与输出 Token 的请求），单位 token'
    AFTER cache_pair_known_count,
  ADD COLUMN tps_eligible_duration_ms
    BIGINT UNSIGNED NOT NULL DEFAULT 0
    COMMENT '配对可计算 TPS 的生成耗时总和（与 tps_eligible_output_tokens 成对记录），单位毫秒'
    AFTER tps_eligible_output_tokens,
  ADD COLUMN tps_pair_known_count
    BIGINT UNSIGNED NOT NULL DEFAULT 0
    COMMENT '同时具备输出 Token 与正生成耗时的配对请求样本数，用于计算 TPS 覆盖度'
    AFTER tps_eligible_duration_ms;

CREATE OR REPLACE VIEW bound_telemetry_model_metrics AS
SELECT m.*, i.user_id
FROM telemetry_model_metrics m
JOIN installations i ON i.installation_id = m.installation_id
WHERE i.installation_status <> 'revoked'
  AND i.revoked_at IS NULL;

CREATE TABLE telemetry_quota_snapshots (
  id              BIGINT UNSIGNED NOT NULL AUTO_INCREMENT COMMENT '代理主键，自增 ID',
  created_at      BIGINT UNSIGNED NOT NULL COMMENT '首次创建时间，UTC 毫秒',
  updated_at      BIGINT UNSIGNED NOT NULL COMMENT '最近更新时间，UTC 毫秒',
  delete_at       BIGINT UNSIGNED NULL COMMENT '软删除时间，UTC 毫秒；NULL 表示有效',
  extra           JSON NOT NULL DEFAULT (JSON_OBJECT()) COMMENT '非必需扩展属性 JSON 对象，不存凭据或必需业务字段',
  installation_id CHAR(30) CHARACTER SET ascii COLLATE ascii_bin NOT NULL COMMENT '上报配额的设备安装 ID，关联 installations.installation_id',
  harness_id      VARCHAR(64) CHARACTER SET ascii COLLATE ascii_bin NOT NULL COMMENT '工具标识，如 codex、claude-code、zcode、antigravity',
  plan_name       VARCHAR(64) NULL COMMENT '订阅档位展示名，如 Pro、Max、Ultra；未知时 NULL',
  quota_status    VARCHAR(24) CHARACTER SET ascii COLLATE ascii_bin NOT NULL COMMENT '配额状态：ready、auth_required、no_quota、unlimited、unavailable',
  observed_at     BIGINT UNSIGNED NOT NULL COMMENT '采集器观测到该配额快照的原始时间，UTC 毫秒',
  windows_json    JSON NOT NULL COMMENT '配额窗口 JSON 数组：[{windowKey,label,provider,windowMinutes,usedPercent,resetsAt,burnRatePerHour,pace,projectedExhaustAt}]',
  baseline_json   JSON NOT NULL DEFAULT (JSON_OBJECT()) COMMENT '各窗口线性消耗速率预测基线 JSON 对象：{windowKey:{resetsAt,observedAt,usedPercent}}',
  PRIMARY KEY (id),
  UNIQUE KEY uk_quota_installation_harness (installation_id, harness_id),
  KEY idx_quota_observed (observed_at),
  CONSTRAINT fk_quota_installation
    FOREIGN KEY (installation_id) REFERENCES installations (installation_id) ON DELETE CASCADE,
  CONSTRAINT chk_quota_status
    CHECK (quota_status IN ('ready', 'auth_required', 'no_quota', 'unlimited', 'unavailable'))
) ENGINE = InnoDB
  COMMENT = '各设备各 AI 工具的最新配额窗口快照及消耗速率预测基线';

CREATE OR REPLACE VIEW bound_telemetry_quota_snapshots AS
SELECT q.*, i.user_id, i.device_name, i.os_type
FROM telemetry_quota_snapshots q
JOIN installations i ON i.installation_id = q.installation_id
WHERE q.delete_at IS NULL
  AND i.installation_status <> 'revoked'
  AND i.revoked_at IS NULL;
