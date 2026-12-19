#!/usr/bin/env bash
# =============================================================================
# cnb-dispatch.sh — CNB 优先 + 三级配额自动降级 + Tier 1 即用即停闭环
#
# 由 .github/workflows/cnb-first-dispatch.yml 调用：先查 CNB 组织当月额度，
# 优先把任务放进 1600h 开发池（services: [vscode]），其次放进 160h 构建池
# （无 services: [vscode]），两池都不够或门控关闭时回退 GitHub Actions。
#
# Tier 1 的“即用即停”：CNB 的 vscode 服务默认在流水线结束后继续保活 10 分钟
# （keepAliveTimeout 默认 600000ms），这 10 分钟仍按开发池计费。因此一旦所有
# 业务 stage-* 结束（或 BeforeEnd 开始、整体结束），脚本会立刻调用
#   POST https://api.cnb.cool/workspace/stop
#   POST https://api.cnb.cool/workspace/delete
# 回收工作区，避免空闲核时浪费。
#
# 输入环境变量（全部可选，未设置时使用默认值）：
#   CNB_ORG                 组织 slug，默认 sladjkhfjklashfas
#   CNB_REPO                仓库 slug，默认 sladjkhfjklashfas/Phira-Pro
#   CNB_TOKEN               CNB 访问令牌（仓库 Secret；绝不打印、绝不落盘）
#   CNB_TRIGGER_ENABLED     必须显式等于 true 才允许远程调用 CNB API，默认 false
#   CNB_DEVPOOL_EVENT       开发池事件，默认 api_trigger_build_devpool
#   CNB_CIPOOL_EVENT        构建池事件，默认 api_trigger_build_cipool
#   CNB_TARGET_BRANCH       目标分支（build/start 的 branch）
#   CNB_TARGET_SHA          目标提交（build/start 的 sha）
#   CNB_DEV_RESERVE_SEC     开发池预留核秒，默认 72000（20 核时）
#   CNB_CI_RESERVE_SEC      构建池预留核秒，默认 18000（5 核时）
#   CNB_POLL_INTERVAL_SEC   状态轮询间隔秒，默认 15
#   CNB_POLL_TIMEOUT_SEC    状态轮询超时秒，默认 5400
#   CNB_EXPECTED_STAGES     该事件声明的业务 stage 数量（防止状态尚未上报全部 stage 时
#                           过早判定“全部结束”；默认 0 表示不校验）
#
# CNB_TOKEN 需要的权限：
#   group-resource:r        查询组织额度（/charge/quota、/charge/volume）
#   repo-cnb-trigger:rw     启动构建、查询构建状态
#   account-engage:rw       停止/删除开发环境（Tier 1 即用即停）
#
# 写入 $GITHUB_OUTPUT：
#   executed_on     cnb_devpool | cnb_cipool | fallback_github
#   cnb_sn          CNB 构建号（回退时为空）
#   cnb_status      success | failure | timeout | not_started
#   fallback_reason 回退原因（在 CNB 上执行时为空）
# =============================================================================
set -euo pipefail

CNB_API_BASE="https://api.cnb.cool"
CNB_ORG="${CNB_ORG:-sladjkhfjklashfas}"
CNB_REPO="${CNB_REPO:-sladjkhfjklashfas/Phira-Pro}"
CNB_TRIGGER_ENABLED="${CNB_TRIGGER_ENABLED:-false}"
CNB_DEVPOOL_EVENT="${CNB_DEVPOOL_EVENT:-api_trigger_build_devpool}"
CNB_CIPOOL_EVENT="${CNB_CIPOOL_EVENT:-api_trigger_build_cipool}"
CNB_TARGET_BRANCH="${CNB_TARGET_BRANCH:-}"
CNB_TARGET_SHA="${CNB_TARGET_SHA:-}"
CNB_DEV_RESERVE_SEC="${CNB_DEV_RESERVE_SEC:-72000}"
CNB_CI_RESERVE_SEC="${CNB_CI_RESERVE_SEC:-18000}"
CNB_POLL_INTERVAL_SEC="${CNB_POLL_INTERVAL_SEC:-15}"
CNB_POLL_TIMEOUT_SEC="${CNB_POLL_TIMEOUT_SEC:-5400}"
CNB_EXPECTED_STAGES="${CNB_EXPECTED_STAGES:-0}"
CNB_TOKEN="${CNB_TOKEN:-}"
GITHUB_OUTPUT_FILE="${GITHUB_OUTPUT:-}"

# 连续多少次状态查询失败后判定 API 不可达（按默认 15s 间隔约 2 分钟）。
CNB_STATUS_MAX_FAILURES=8

WORK_DIR="$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/cnb-dispatch.XXXXXX")"
WORKSPACE_SN=""
WORKSPACE_MODE=0
WORKSPACE_CLEANED=0

log() {
    printf '[cnb-dispatch] %s\n' "$*"
}

# 写入 GitHub Actions step output；同时回显到日志便于排查。
set_output() {
    local key="$1"
    local value="${2:-}"
    value="${value//$'\n'/ }"
    if [ -n "$GITHUB_OUTPUT_FILE" ]; then
        printf '%s=%s\n' "$key" "$value" >>"$GITHUB_OUTPUT_FILE"
    fi
    printf '[cnb-dispatch] output %s=%s\n' "$key" "$value"
}

# -----------------------------------------------------------------------------
# HTTP helpers
# -----------------------------------------------------------------------------

# cnb_request <METHOD> <PATH> [JSON_BODY]
# Token 通过 curl 的 --config -（stdin）传入，不出现在命令行参数、日志或磁盘。
cnb_request() {
    local method="$1"
    local path="$2"
    local body="${3:-}"
    local url="${CNB_API_BASE}${path}"
    local -a args=(-sS --connect-timeout 15 --max-time 60 --fail-with-body -X "$method" "$url")

    if [ -n "$body" ]; then
        args+=(-H 'Content-Type: application/json' --data "$body")
    fi

    printf 'header = "Authorization: Bearer %s"\nheader = "Accept: application/vnd.cnb.api+json"\n' "$CNB_TOKEN" \
        | curl --config - "${args[@]}"
}

# 生成 build/start 请求体（branch/sha 只在非空时携带）。
build_start_body() {
    local event="$1"
    python3 "$WORK_DIR/start_body.py" "$event" "$CNB_TARGET_BRANCH" "$CNB_TARGET_SHA"
}

# -----------------------------------------------------------------------------
# 工作区兜底清理（Tier 1 专用）
# -----------------------------------------------------------------------------

stop_workspace() {
    local sn="$1"
    local body
    [ -n "$sn" ] || return 0
    if [ "$WORKSPACE_CLEANED" -eq 1 ]; then
        return 0
    fi
    WORKSPACE_CLEANED=1

    body="$(python3 -c 'import json, sys; print(json.dumps({"sn": sys.argv[1]}))' "$sn")"
    if cnb_request POST "/workspace/stop" "$body" >/dev/null 2>&1; then
        log "workspace/stop 成功：sn=${sn}"
    else
        log "workspace/stop 失败（忽略）：sn=${sn}"
    fi
    if cnb_request POST "/workspace/delete" "$body" >/dev/null 2>&1; then
        log "workspace/delete 成功：sn=${sn}"
    else
        log "workspace/delete 失败（忽略）：sn=${sn}"
    fi
}

cleanup() {
    local status=$?
    if [ "$WORKSPACE_MODE" -eq 1 ] && [ -n "$WORKSPACE_SN" ]; then
        # 无论正常结束、失败还是被中断，都兜底回收开发池工作区。
        stop_workspace "$WORKSPACE_SN" || true
    fi
    rm -rf "$WORK_DIR"
    exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# -----------------------------------------------------------------------------
# 结果输出
# -----------------------------------------------------------------------------

fallback_github() {
    local reason="$1"
    local sn="${2:-}"
    log "回退 GitHub Actions：${reason}"
    set_output executed_on fallback_github
    set_output cnb_sn "$sn"
    set_output cnb_status not_started
    set_output fallback_reason "$reason"
    exit 0
}

finish_cnb() {
    local executed_on="$1"
    local sn="$2"
    local ok="$3"
    local status="failure"
    if [ "$ok" -eq 1 ]; then
        status="success"
    fi
    set_output executed_on "$executed_on"
    set_output cnb_sn "$sn"
    set_output cnb_status "$status"
    set_output fallback_reason ""
    if [ "$ok" -eq 1 ]; then
        exit 0
    fi
    exit 1
}

finish_timeout() {
    local executed_on="$1"
    local sn="$2"
    set_output executed_on "$executed_on"
    set_output cnb_sn "$sn"
    set_output cnb_status timeout
    set_output fallback_reason ""
    exit 1
}

# -----------------------------------------------------------------------------
# 额度查询
# -----------------------------------------------------------------------------

# 读取一次构建状态，解析结果放入全局变量。
read_status() {
    local sn="$1"
    local response parsed key value
    response="$(cnb_request GET "/${CNB_REPO}/-/build/status/${sn}")" || return 1
    parsed="$(printf '%s' "$response" | python3 "$WORK_DIR/status.py")" || return 1

    OVERALL=""
    PIPELINES_TOTAL=0
    PIPELINES_TERMINAL=0
    BUSINESS_TOTAL=0
    BUSINESS_TERMINAL=0
    BUSINESS_FAILED=0
    BUSINESS_SUCCESS=0
    BEFORE_END=""
    STATUS_PARSE_ERROR=0

    while IFS='=' read -r key value; do
        case "$key" in
            overall) OVERALL="$value" ;;
            pipelines_total) PIPELINES_TOTAL="$value" ;;
            pipelines_terminal) PIPELINES_TERMINAL="$value" ;;
            business_total) BUSINESS_TOTAL="$value" ;;
            business_terminal) BUSINESS_TERMINAL="$value" ;;
            business_failed) BUSINESS_FAILED="$value" ;;
            business_success) BUSINESS_SUCCESS="$value" ;;
            before_end) BEFORE_END="$value" ;;
            status_parse_error) STATUS_PARSE_ERROR="$value" ;;
        esac
    done <<<"$parsed"
    return 0
}

# poll_build <sn> <devpool|cipool>
#   devpool: 业务 stage-* 全部结束后立即返回（用于即用即停）
#   cipool:  等待整体终态
# 返回：0 到达停止条件；2 轮询超时；3 状态 API 连续失败
poll_build() {
    local sn="$1"
    local mode="$2"
    local deadline=$(( $(date +%s) + CNB_POLL_TIMEOUT_SEC ))
    local failures=0

    while :; do
        if read_status "$sn"; then
            if [ "$STATUS_PARSE_ERROR" -eq 1 ]; then
                failures=$((failures + 1))
                log "状态响应无法解析（连续 ${failures} 次）"
                if [ "$failures" -ge "$CNB_STATUS_MAX_FAILURES" ]; then
                    return 3
                fi
            else
                failures=0
                log "状态：overall=${OVERALL:-unknown} pipeline=${PIPELINES_TERMINAL}/${PIPELINES_TOTAL} 业务 stage=${BUSINESS_TERMINAL}/${BUSINESS_TOTAL}（成功 ${BUSINESS_SUCCESS}，失败 ${BUSINESS_FAILED}）BeforeEnd=${BEFORE_END:-none}"
                if [ "$mode" = "devpool" ]; then
                    if [ "$BUSINESS_TOTAL" -gt 0 ] && [ "$BUSINESS_TOTAL" -ge "$CNB_EXPECTED_STAGES" ] \
                        && [ "$BUSINESS_TERMINAL" -eq "$BUSINESS_TOTAL" ]; then
                        log "所有业务 stage-* 已脱离运行态"
                        return 0
                    fi
                    case "$BEFORE_END" in
                        start|running|success|error|cancel|canceled)
                            log "BeforeEnd 已进入 ${BEFORE_END}"
                            return 0
                            ;;
                    esac
                fi
                case "$OVERALL" in
                    success|error|cancel|canceled)
                        return 0
                        ;;
                esac
            fi
        else
            failures=$((failures + 1))
            log "状态查询失败（连续 ${failures} 次）"
            if [ "$failures" -ge "$CNB_STATUS_MAX_FAILURES" ]; then
                return 3
            fi
        fi

        if [ "$(date +%s)" -ge "$deadline" ]; then
            log "轮询超过 ${CNB_POLL_TIMEOUT_SEC}s 仍未到达停止条件"
            return 2
        fi
        sleep "$CNB_POLL_INTERVAL_SEC"
    done
}

# 按业务 stage-* 判定真实成败；没有业务 stage 时退回整体状态。
judge_build() {
    if [ "$BUSINESS_TOTAL" -gt 0 ]; then
        if [ "$BUSINESS_FAILED" -ne 0 ]; then
            return 1
        fi
        if [ "$BUSINESS_TERMINAL" -ne "$BUSINESS_TOTAL" ]; then
            return 1
        fi
        return 0
    fi
    [ "$OVERALL" = "success" ]
}

# -----------------------------------------------------------------------------
# 启动构建
# -----------------------------------------------------------------------------

STARTED_SN=""

start_cnb_build() {
    local event="$1"
    local body response
    body="$(build_start_body "$event")" || return 1
    if ! response="$(cnb_request POST "/${CNB_REPO}/-/build/start" "$body")"; then
        log "build/start 请求失败（event=${event}）"
        return 1
    fi
    STARTED_SN="$(printf '%s' "$response" | python3 "$WORK_DIR/start.py")" || return 1
    [ -n "$STARTED_SN" ]
}

# -----------------------------------------------------------------------------
# Python 辅助脚本（只使用标准库）
# -----------------------------------------------------------------------------

cat >"$WORK_DIR/quota.py" <<'PY'
import json
import sys


def load(path):
    with open(path, encoding="utf-8") as handle:
        return json.load(handle)


def value(mapping, key):
    raw = mapping.get(key)
    if raw is None:
        return 0
    return int(raw)


quota = load(sys.argv[1])
volume = load(sys.argv[2])
if isinstance(quota, dict) and isinstance(quota.get("data"), dict):
    quota = quota["data"]
if isinstance(volume, dict) and isinstance(volume.get("data"), dict):
    volume = volume["data"]
if not isinstance(quota, dict) or not isinstance(volume, dict):
    raise SystemExit("unexpected quota response shape")
if quota.get("errcode") not in (None, 0):
    raise SystemExit(str(quota.get("errmsg") or "quota api error"))
for field in ("dev_in_sec", "ci_in_sec"):
    if not isinstance(quota.get(field), dict):
        raise SystemExit("quota response is missing " + field)

dev_remaining = value(quota["dev_in_sec"], "total") - value(volume, "dev_in_sec") - value(volume, "freeze_dev_in_sec")
ci_remaining = value(quota["ci_in_sec"], "total") - value(volume, "ci_in_sec") - value(volume, "freeze_ci_in_sec")
print(f"{dev_remaining} {ci_remaining}")
PY

cat >"$WORK_DIR/start_body.py" <<'PY'
import json
import sys

event, branch, sha = sys.argv[1], sys.argv[2], sys.argv[3]
payload = {"event": event, "sync": "false", "title": "CNB-first: " + event}
if branch:
    payload["branch"] = branch
if sha:
    payload["sha"] = sha
print(json.dumps(payload))
PY

cat >"$WORK_DIR/start.py" <<'PY'
import json
import sys

raw = sys.stdin.read()
try:
    data = json.loads(raw)
except ValueError:
    print("build/start 返回了无法解析的响应", file=sys.stderr)
    raise SystemExit(1)
if isinstance(data, dict) and isinstance(data.get("data"), dict):
    data = data["data"]
if not isinstance(data, dict) or data.get("success") is not True or not data.get("sn"):
    message = data.get("message") if isinstance(data, dict) else ""
    print("build/start 未成功：" + str(message or "unknown error"), file=sys.stderr)
    raise SystemExit(1)
print(data["sn"])
PY

cat >"$WORK_DIR/status.py" <<'PY'
import json
import sys

TERMINAL = {"success", "error", "cancel", "canceled", "skipped"}
FAILED = {"error", "cancel", "canceled"}


def norm(value):
    return str(value or "").strip().lower()


raw = sys.stdin.read()
try:
    data = json.loads(raw)
except ValueError:
    print("status_parse_error=1")
    raise SystemExit(0)

if isinstance(data, dict) and isinstance(data.get("data"), dict):
    data = data["data"]
if not isinstance(data, dict) or data.get("errcode") not in (None, 0):
    print("status_parse_error=1")
    raise SystemExit(0)

pipelines = data.get("pipelinesStatus") or {}
if isinstance(pipelines, list):
    pipelines = {str(index): item for index, item in enumerate(pipelines)}
if not isinstance(pipelines, dict):
    pipelines = {}

business = []
before_end = ""
pipelines_total = 0
pipelines_terminal = 0

for pipeline in pipelines.values():
    if not isinstance(pipeline, dict):
        continue
    pipelines_total += 1
    if norm(pipeline.get("status")) in TERMINAL:
        pipelines_terminal += 1
    stages = pipeline.get("stages") or []
    if not isinstance(stages, list):
        continue
    for stage in stages:
        if not isinstance(stage, dict):
            continue
        name = str(stage.get("name") or "").strip()
        status = norm(stage.get("status"))
        if name.startswith("stage-"):
            business.append(status)
        elif name.lower().replace("_", "") == "beforeend":
            before_end = status

business_total = len(business)
business_terminal = sum(1 for status in business if status in TERMINAL)
business_failed = sum(1 for status in business if status in FAILED)
business_success = sum(1 for status in business if status == "success")
overall = norm(data.get("status"))

print(f"overall={overall}")
print(f"pipelines_total={pipelines_total}")
print(f"pipelines_terminal={pipelines_terminal}")
print(f"business_total={business_total}")
print(f"business_terminal={business_terminal}")
print(f"business_failed={business_failed}")
print(f"business_success={business_success}")
print(f"before_end={before_end}")
PY

# -----------------------------------------------------------------------------
# 主流程
# -----------------------------------------------------------------------------

main() {
    local quota_json volume_json remaining
    local dev_remaining ci_remaining
    local reason=""
    local started=0
    local poll_rc=0
    local build_ok=1

    for pair in \
        "CNB_DEV_RESERVE_SEC=${CNB_DEV_RESERVE_SEC}" \
        "CNB_CI_RESERVE_SEC=${CNB_CI_RESERVE_SEC}" \
        "CNB_POLL_INTERVAL_SEC=${CNB_POLL_INTERVAL_SEC}" \
        "CNB_POLL_TIMEOUT_SEC=${CNB_POLL_TIMEOUT_SEC}" \
        "CNB_EXPECTED_STAGES=${CNB_EXPECTED_STAGES}"; do
        name="${pair%%=*}"
        number="${pair#*=}"
        case "$number" in
            ''|*[!0-9]*)
                log "${name} 不是非负整数：${number}"
                exit 1
                ;;
        esac
    done

    if [ "$CNB_TRIGGER_ENABLED" != "true" ]; then
        log "CNB_TRIGGER_ENABLED=${CNB_TRIGGER_ENABLED}（未显式设为 true），不远程调用 CNB API"
        fallback_github trigger_gate_disabled
    fi

    if [ -z "$CNB_TOKEN" ]; then
        log "未配置 CNB_TOKEN Secret"
        fallback_github missing_cnb_token
    fi

    log "目标：branch=${CNB_TARGET_BRANCH:-<default>} sha=${CNB_TARGET_SHA:-<latest>}"
    log "Tier 0：查询组织 ${CNB_ORG} 当月额度"
    if ! quota_json="$(cnb_request GET "/${CNB_ORG}/-/charge/quota")"; then
        fallback_github quota_api_unreachable
    fi
    if ! volume_json="$(cnb_request GET "/${CNB_ORG}/-/charge/volume")"; then
        fallback_github quota_api_unreachable
    fi
    printf '%s' "$quota_json" >"$WORK_DIR/quota.json"
    printf '%s' "$volume_json" >"$WORK_DIR/volume.json"
    if ! remaining="$(python3 "$WORK_DIR/quota.py" "$WORK_DIR/quota.json" "$WORK_DIR/volume.json")"; then
        log "额度响应解析失败"
        fallback_github quota_api_unreachable
    fi
    dev_remaining="${remaining%% *}"
    ci_remaining="${remaining##* }"
    log "开发池剩余 ${dev_remaining} 核秒（预留 ${CNB_DEV_RESERVE_SEC}），构建池剩余 ${ci_remaining} 核秒（预留 ${CNB_CI_RESERVE_SEC}）"

    # ---- Tier 1：1600h 开发池（services: [vscode]） ----
    if [ "$dev_remaining" -ge "$CNB_DEV_RESERVE_SEC" ]; then
        log "Tier 1：尝试开发池事件 ${CNB_DEVPOOL_EVENT}"
        if start_cnb_build "$CNB_DEVPOOL_EVENT"; then
            started=1
            WORKSPACE_MODE=1
            WORKSPACE_SN="$STARTED_SN"
            log "Tier 1 已启动：sn=${STARTED_SN}，已登记工作区兜底清理"
            poll_rc=0
            poll_build "$STARTED_SN" devpool || poll_rc=$?
            if [ "$poll_rc" -eq 0 ]; then
                build_ok=1
                judge_build || build_ok=0
                stop_workspace "$STARTED_SN"
                finish_cnb cnb_devpool "$STARTED_SN" "$build_ok"
            elif [ "$poll_rc" -eq 2 ]; then
                stop_workspace "$STARTED_SN"
                finish_timeout cnb_devpool "$STARTED_SN"
            else
                stop_workspace "$STARTED_SN"
                fallback_github status_api_unreachable "$STARTED_SN"
            fi
        else
            reason="devpool_start_failed"
            log "Tier 1 启动失败，降级 Tier 2"
        fi
    else
        reason="devpool_quota_below_reserve"
        log "Tier 1 跳过：开发池剩余 ${dev_remaining} < 预留 ${CNB_DEV_RESERVE_SEC}"
    fi

    # ---- Tier 2：160h 构建池（无 services: [vscode]） ----
    if [ "$started" -eq 0 ]; then
        if [ "$ci_remaining" -ge "$CNB_CI_RESERVE_SEC" ]; then
            log "Tier 2：尝试构建池事件 ${CNB_CIPOOL_EVENT}"
            if start_cnb_build "$CNB_CIPOOL_EVENT"; then
                started=1
                log "Tier 2 已启动：sn=${STARTED_SN}"
                poll_rc=0
                poll_build "$STARTED_SN" cipool || poll_rc=$?
                if [ "$poll_rc" -eq 0 ]; then
                    build_ok=1
                    judge_build || build_ok=0
                    finish_cnb cnb_cipool "$STARTED_SN" "$build_ok"
                elif [ "$poll_rc" -eq 2 ]; then
                    finish_timeout cnb_cipool "$STARTED_SN"
                else
                    fallback_github status_api_unreachable "$STARTED_SN"
                fi
            else
                fallback_github cipool_start_failed
            fi
        else
            log "Tier 2 跳过：构建池剩余 ${ci_remaining} < 预留 ${CNB_CI_RESERVE_SEC}（${reason}）"
            fallback_github quota_exhausted
        fi
    fi
}

main "$@"
