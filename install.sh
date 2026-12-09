#!/bin/sh
# Uptime Polaris Agent installer / Uptime Polaris Agent 安装器。
# sh install.sh --endpoint https://status.example.com --token TOKEN
# Parse the full piped script before execution. / 完整解析后再执行。
{
set -eu

AGENT_NAME="polaris-agent"

ENDPOINT=""
TOKEN=""
ENDPOINT_SET=0
TOKEN_SET=0
SAMPLE_INTERVAL=""
REPORT_INTERVAL=""
MODE="auto"
INCLUDE_NICS=""
EXCLUDE_NICS=""
INCLUDE_MOUNTS=""
EXCLUDE_MOUNTS=""
INSTALL_DIR=""
SERVICE_NAME="$AGENT_NAME"
PLATFORM=""
UNINSTALL=0
AUTO_UPDATE=""
REGISTER_COMMAND=1

# A credential may arrive in the environment rather than in argv. argv is
# world-readable through ps and /proc/<pid>/cmdline; /proc/<pid>/environ is
# owner-only, so this keeps the token out of every other user's view. The
# pasted command still lands in the caller's own shell history - that part
# cannot be fixed from inside the script, so the docs say so.
# 凭据可以通过环境传入，而非 argv。其他用户可通过 ps 和 /proc/<pid>/cmdline
# 读取 argv，但 /proc/<pid>/environ 仅限所有者读取，从而避免其他用户看到令牌。
# 粘贴的命令仍会进入调用者自己的 shell 历史，脚本无法解决此问题，文档会说明。
#
# process environment variable, and reusing the name would imply a link that
# does not exist.
# 进程环境变量；复用名称会暗示一个实际上不存在的关联。
if [ -z "$TOKEN" ] && [ -n "${POLARIS_AGENT_TOKEN:-}" ]; then TOKEN="$POLARIS_AGENT_TOKEN"; TOKEN_SET=1; fi

while [ $# -gt 0 ]; do
  case "$1" in
    --endpoint)  ENDPOINT="${2:-}"; ENDPOINT_SET=1; shift 2 ;;
    --token)     TOKEN="${2:-}";    TOKEN_SET=1; shift 2 ;;
    --sample-interval) SAMPLE_INTERVAL="${2:-}"; shift 2 ;;
    --report-interval) REPORT_INTERVAL="${2:-}"; shift 2 ;;
    --mode) MODE="${2:-}"; shift 2 ;;
    --include-nics) INCLUDE_NICS="${2:-}"; shift 2 ;;
    --exclude-nics) EXCLUDE_NICS="${2:-}"; shift 2 ;;
    --include-mounts) INCLUDE_MOUNTS="${2:-}"; shift 2 ;;
    --exclude-mounts) EXCLUDE_MOUNTS="${2:-}"; shift 2 ;;
    --install-dir) INSTALL_DIR="${2:-}"; shift 2 ;;
    --service-name) SERVICE_NAME="${2:-}"; shift 2 ;;
    --platform) PLATFORM="${2:-}"; shift 2 ;;
    --auto-update) AUTO_UPDATE=1; shift ;;
    --disable-auto-update) AUTO_UPDATE=0; shift ;;
    --register-command) REGISTER_COMMAND=1; shift ;;
    --no-register-command) REGISTER_COMMAND=0; shift ;;
    --uninstall) UNINSTALL=1; shift ;;
    -h|--help)
      echo "usage: install.sh --endpoint URL --token TOKEN [--sample-interval SEC] [--report-interval SEC] [--uninstall]"
      exit 0 ;;
    *) echo "unknown flag: $1" >&2; exit 2 ;;
  esac
done


say()  { printf '%s\n' "$*"; }
warn() { printf '%s\n' "$*" >&2; }
die()  { printf '%s\n' "$*" >&2; exit 1; }

# ---------------------------------------------------------------------------
# 1. Probe the host
# 1. 探测主机
# ---------------------------------------------------------------------------

# In a container? PID 1 is the giveaway on modern Docker (it may be the app,
# not an init), and the two marker files cover older runtimes.
# 检测容器：现代 Docker 可通过 PID 1 判断（它可能是应用而非 init），
# 两个标记文件则覆盖较旧的运行时。
IN_CONTAINER=0
[ -f /.dockerenv ] && IN_CONTAINER=1
[ -f /run/.containerenv ] && IN_CONTAINER=1
if [ -r /proc/1/cgroup ]; then
  case "$(cat /proc/1/cgroup 2>/dev/null)" in
    *docker*|*kubepods*|*containerd*|*lxc*) IN_CONTAINER=1 ;;
  esac
fi

# Root? Everything about where files can go depends on it.
# 是否为 root 决定文件可以放置的位置。
IS_ROOT=0
[ "$(id -u 2>/dev/null || echo 1)" = "0" ] && IS_ROOT=1
[ "$MODE" != system ] || [ "$IS_ROOT" = 1 ] || die "system mode needs root; use sudo or select --mode user"

# An init system we can hand the job to. systemd is checked by whether the
# *system bus* answers, not by whether the binary exists: a container often
# has /usr/bin/systemctl with no PID 1 to talk to, and 'systemctl enable'
# there fails with a confusing "System has not been booted with systemd".
# 通过系统总线是否响应来检测 systemd，而不只是检查二进制文件：容器常有
# /usr/bin/systemctl，却没有可通信的 PID 1，此时 'systemctl enable' 会报出
# 容易令人困惑的 "System has not been booted with systemd"。
HAVE_SYSTEMD=0
if command -v systemctl >/dev/null 2>&1 && [ "$IN_CONTAINER" = "0" ]; then
  if systemctl is-system-running >/dev/null 2>&1 || [ -d /run/systemd/system ]; then
    HAVE_SYSTEMD=1
  fi
fi

HAVE_OPENRC=0
command -v rc-update >/dev/null 2>&1 && command -v rc-service >/dev/null 2>&1 && HAVE_OPENRC=1

# Supervisors that watch a process and restart it. This is what makes a
# container install survive the app crashing, and on a container that has one
# it is strictly better than nohup.
# 检测可监视并重启进程的管理器。容器中有管理器时，它比 nohup 更可靠，
# 能在应用崩溃后重新启动 Agent。
HAVE_SUPERVISORD=0
command -v supervisorctl >/dev/null 2>&1 && HAVE_SUPERVISORD=1
[ -d /etc/supervisor/conf.d ] && HAVE_SUPERVISORD=1
HAVE_S6=0
[ -d /etc/s6-overlay ] || [ -d /run/s6 ] && HAVE_S6=1

# A crontab that honours @reboot. BusyBox crond ignores it, so its presence is
# not enough - but a false positive here only costs a failed start attempt,
# while a false negative costs persistence we could have had.
# 检测支持 @reboot 的 crontab。BusyBox crond 会忽略它，因此存在 crontab
# 并不足以保证支持；误判只会导致一次启动失败，漏判则会错失可用的保活方式。
HAVE_CRON=0
command -v crontab >/dev/null 2>&1 && HAVE_CRON=1

# How to fetch. curl is preferred only because it fails loudly on HTTP errors
# without extra flags; wget is the fallback and is what slim images ship.
# 下载优先使用 curl，因为它无需额外参数即可明确报告 HTTP 错误；精简镜像可回退到 wget。
FETCH=""
if command -v curl >/dev/null 2>&1; then FETCH="curl"
elif command -v wget >/dev/null 2>&1; then FETCH="wget"
elif command -v busybox >/dev/null 2>&1 && busybox wget --help >/dev/null 2>&1; then FETCH="busybox-wget"
fi

# Package manager, for installing a missing downloader.
# 检测包管理器，用于安装缺失的下载工具。
PKG=""
for c in apt-get apk dnf yum zypper pacman; do
  command -v "$c" >/dev/null 2>&1 && { PKG="$c"; break; }
done

OS="$(uname -s | tr '[:upper:]' '[:lower:]')"
# uname -s is not a platform name: it reports "Darwin" on macOS, and on
# Git Bash / MSYS / Cygwin it reports things like "mingw64_nt-10.0-26100".
# Everything unrecognised is treated as Linux, the honest default for a POSIX
# shell on a machine this installer is meant for.
# uname -s 返回的不是平台名：macOS 返回 "Darwin"，Git Bash、MSYS 和 Cygwin
# 返回类似 "mingw64_nt-10.0-26100" 的值。未识别的环境按 Linux 处理，
# 这是本安装器目标 POSIX 主机的合理默认值。
case "$OS" in
  darwin)                OS="darwin" ;;
  mingw*|msys*|cygwin*|windows*) OS="windows" ;;
  *)                     OS="linux" ;;
esac

ARCH="$(uname -m)"
case "$ARCH" in
  x86_64|amd64) ARCH="x86_64" ;;
  aarch64|arm64) ARCH="aarch64" ;;
  # 32-bit ARM and i686 have no prebuilt probe. Saying so here is better than
  # requesting a file that cannot exist.
  # 32 位 ARM 和 i686 没有预构建 Agent；在这里提示，而不是请求不存在的文件。
  *) die "unsupported architecture: $ARCH
Prebuilt probes exist for x86_64 and aarch64. To use another, build one with
'npm run build' in the polaris-agent repository and host the binary yourself." ;;
esac
DETECTED_PLATFORM="$OS-$ARCH"
[ -z "$PLATFORM" ] || [ "$PLATFORM" = "$DETECTED_PLATFORM" ] || die "selected build $PLATFORM does not match this host ($DETECTED_PLATFORM)"

# ---------------------------------------------------------------------------
# 2. State the plan
# 2. 显示计划
# ---------------------------------------------------------------------------

say "Uptime Polaris Agent installer"
say "  host        : $OS/$ARCH"
say "  container   : $([ "$IN_CONTAINER" = 1 ] && echo yes || echo no)"
say "  root        : $([ "$IS_ROOT" = 1 ] && echo yes || echo no)"
say "  init        : $([ "$HAVE_SYSTEMD" = 1 ] && echo systemd || { [ "$HAVE_OPENRC" = 1 ] && echo openrc || echo none; })"
say "  supervisor  : $([ "$HAVE_SUPERVISORD" = 1 ] && echo supervisord || { [ "$HAVE_S6" = 1 ] && echo s6 || echo none; })"
say "  downloader  : ${FETCH:-none}"
say ""

# ---------------------------------------------------------------------------
# 3. Where files go
# 3. 文件存放位置
# ---------------------------------------------------------------------------

case "$SERVICE_NAME" in *[!A-Za-z0-9_.@-]*|'' ) die "invalid service name" ;; esac
if [ -n "$INSTALL_DIR" ]; then
  case "$INSTALL_DIR" in /*) ;; *) die "install directory must be an absolute path" ;; esac
  case "$INSTALL_DIR" in *'
'*) die "install directory cannot contain a newline" ;; esac
  printf '%s' "$INSTALL_DIR" | LC_ALL=C grep -Eq '^[A-Za-z0-9._/ -]+$' || die "install directory may contain only letters, digits, spaces, '.', '_', '-', and '/'"
  BIN_DIR="$INSTALL_DIR/bin"
  CFG_DIR="$INSTALL_DIR/config"
elif [ "$IS_ROOT" = 1 ]; then
  BIN_DIR="/usr/local/lib/polaris-agent"
  CFG_DIR="/etc/$AGENT_NAME"
else
  BIN_DIR="${HOME:-/tmp}/.local/lib/polaris-agent"
  CFG_DIR="${XDG_CONFIG_HOME:-${HOME:-/tmp}/.config}/$AGENT_NAME"
fi
DEST="$BIN_DIR/$AGENT_NAME"

# The token goes in a file, not on the command line. A command line is visible
# to every user via /proc and ps, and ends up in shell history and in the
# unit file - a credential in three places it does not need to be.
# 令牌写入文件而不是命令行：所有用户可通过 /proc 和 ps 查看命令行，
# 它还会进入 shell 历史和服务单元文件，让凭据暴露在不必要的位置。
CFG="$CFG_DIR/config.json"
LOG_PATH="$CFG_DIR/agent.log"
DOCKER_DIR="$CFG_DIR/docker-$SERVICE_NAME"
INSTALL_MARKER="$CFG_DIR/.$AGENT_NAME-managed"
CRON_MARKER="# $AGENT_NAME-managed:$SERVICE_NAME:$INSTALL_DIR"
SERVICE_MARKER="# $AGENT_NAME-managed:$SERVICE_NAME:$INSTALL_DIR"

filter_owned_cron() {
  awk -v marker="$CRON_MARKER" 'length($0) >= length(marker) && substr($0, length($0) - length(marker) + 1) == marker { next } { print }'
}

update_owned_cron() {
  CRON_DIR=$(mktemp -d "$CFG_DIR/.crontab.XXXXXX") || die "cannot stage crontab update"
  if LC_ALL=C crontab -l > "$CRON_DIR/current" 2> "$CRON_DIR/error"; then
    :
  else
    cron_status=$?
    cron_error=$(cat "$CRON_DIR/error") || die "cannot read crontab diagnostics"
    if [ "$cron_status" -ne 1 ] || [ -s "$CRON_DIR/current" ] ||
       ! LC_ALL=C awk 'NR != 1 || $0 !~ /^(crontab: )?no crontab for [^[:cntrl:]]+$/ { exit 1 } END { if (NR != 1) exit 1 }' "$CRON_DIR/error"; then
      die "cannot read crontab (exit $cron_status): $cron_error"
    fi
  fi
  filter_owned_cron < "$CRON_DIR/current" > "$CRON_DIR/next" || die "cannot filter crontab"
  if [ "$#" -gt 0 ]; then printf '%s\n' "$1" >> "$CRON_DIR/next" || die "cannot stage crontab entry"; fi
  crontab - < "$CRON_DIR/next" || die "cannot write crontab"
  rm -rf "$CRON_DIR"
  CRON_DIR=""
}

list_agent_pids() {
  agent_processes=$(ps -ww -e -o pid= -o args=) || die "cannot list processes to confirm Agent shutdown"
  printf '%s\n' "$agent_processes" | awk -v command="$DEST run --config $CFG" '
    { pid = $1; sub(/^[[:space:]]*[0-9]+[[:space:]]+/, "") }
    $0 == command || index($0, command " ") == 1 { print pid }
  '
}

stop_unsupervised_agent() {
  agent_pids=$(list_agent_pids) || die "cannot find existing Agent processes"
  for old_pid in $agent_pids; do
    kill -TERM "$old_pid" || die "cannot stop the existing Agent process $old_pid"
  done
  attempts=0
  while :; do
    agent_pids=$(list_agent_pids) || die "cannot confirm Agent shutdown"
    [ -n "$agent_pids" ] || return 0
    attempts=$((attempts + 1))
    [ "$attempts" -le 30 ] || die "Agent processes did not stop: $agent_pids"
    sleep 1
  done
}


mkdir -p "$BIN_DIR" "$CFG_DIR" 2>/dev/null || die "cannot create $BIN_DIR (need write permission or root)"
umask 077
LOCK_DIR="$BIN_DIR/.polaris-agent-install.lock"
LOCK_GATE="$BIN_DIR/.polaris-agent-install.gate"
cleanup_install_temp() {
  if [ "${TX_PREPARING:-0}" = 1 ]; then
    rm -f "$TX_DIR/state.tmp" "$TX_DIR/config" "$TX_DIR/binary"
    rmdir "$TX_DIR" 2>/dev/null || true
  fi
  [ -z "${CFG_NEW:-}" ] || rm -f "$CFG_NEW"
  [ -z "${CFG_MERGED:-}" ] || rm -f "$CFG_MERGED"
  [ -z "${BIN_NEW:-}" ] || rm -f "$BIN_NEW"
  [ -z "${PLIST_NEW:-}" ] || rm -f "$PLIST_NEW"
  [ -z "${CRON_DIR:-}" ] || rm -rf "$CRON_DIR"
  [ -z "${TMP_DIR:-}" ] || rm -rf "$TMP_DIR"
  if [ "${LOCK_HELD:-0}" = 1 ]; then
    rm -f "$LOCK_DIR/pid"
    rmdir "$LOCK_DIR" 2>/dev/null || true
  fi
  if [ "${GATE_HELD:-0}" = 1 ]; then rmdir "$LOCK_GATE" 2>/dev/null || true; fi
  if [ "$UNINSTALL" = 1 ]; then rmdir "$BIN_DIR" "$CFG_DIR" 2>/dev/null || true; fi
}
trap cleanup_install_temp 0
trap 'exit 1' HUP INT TERM
mkdir "$LOCK_GATE" 2>/dev/null || die "another installer is acquiring the lock, or $LOCK_GATE is left by an interrupted lock acquisition; verify no installer is running before removing that empty directory"
GATE_HELD=1
if [ -e "$LOCK_DIR" ] || [ -L "$LOCK_DIR" ]; then
  [ -d "$LOCK_DIR" ] && [ ! -L "$LOCK_DIR" ] && [ -f "$LOCK_DIR/pid" ] || die "invalid installer lock $LOCK_DIR; verify no installer is running before removing it"
  lock_pid=$(cat "$LOCK_DIR/pid")
  case "$lock_pid" in ''|*[!0-9]*|0) die "invalid installer lock owner" ;; esac
  if kill -0 "$lock_pid" 2>/dev/null || ps -p "$lock_pid" -o pid= 2>/dev/null | grep -q '[0-9]'; then
    die "another installer is running (pid $lock_pid)"
  fi
  rm -f "$LOCK_DIR/pid"
  rmdir "$LOCK_DIR" || die "cannot remove stale installer lock"
fi
mkdir "$LOCK_DIR" || die "cannot acquire installer lock"
LOCK_HELD=1
printf '%s
' "$$" > "$LOCK_DIR/pid"
rmdir "$LOCK_GATE" || die "cannot release installer lock gate"
GATE_HELD=0

if [ "$UNINSTALL" = 1 ]; then
  if [ -e "$CFG_DIR/.polaris-agent-transaction" ] || [ -L "$CFG_DIR/.polaris-agent-transaction" ]; then
    die "unfinished installation transaction; rerun the installer without --uninstall to recover it first"
  fi
  say "→ removing"
  if [ -f "/etc/systemd/system/$SERVICE_NAME.service" ] && grep -Fxq "$SERVICE_MARKER" "/etc/systemd/system/$SERVICE_NAME.service"; then
    systemctl disable --now "$SERVICE_NAME" || die "cannot stop and disable systemd service $SERVICE_NAME"
    rm -f "/etc/systemd/system/$SERVICE_NAME.service"
    systemctl daemon-reload || die "cannot reload systemd configuration"
  fi
  user_unit="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/$SERVICE_NAME.service"
  if [ -f "$user_unit" ] && grep -Fxq "$SERVICE_MARKER" "$user_unit"; then
    systemctl --user disable --now "$SERVICE_NAME" || die "cannot stop and disable user service $SERVICE_NAME"
    rm -f "$user_unit"
    systemctl --user daemon-reload || die "cannot reload user systemd configuration"
  fi
  if [ "$OS" = "darwin" ]; then
    for plist in "/Library/LaunchDaemons/$SERVICE_NAME.plist" "$HOME/Library/LaunchAgents/$SERVICE_NAME.plist"; do
      if [ -f "$plist" ] && grep -Fxq "<!-- $SERVICE_MARKER -->" "$plist"; then
        domain="gui/$(id -u)"
        case "$plist" in /Library/LaunchDaemons/*) domain="system" ;; esac
        launchctl bootout "$domain" "$plist" || die "cannot stop launchd job $SERVICE_NAME"
        rm -f "$plist"
      fi
    done
  fi
  if [ -f "/etc/init.d/$SERVICE_NAME" ] && grep -Fxq "$SERVICE_MARKER" "/etc/init.d/$SERVICE_NAME"; then
    rc-service "$SERVICE_NAME" stop || die "cannot stop OpenRC service $SERVICE_NAME"
    rc-update del "$SERVICE_NAME" || die "cannot disable OpenRC service $SERVICE_NAME"
    rm -f "/etc/init.d/$SERVICE_NAME"
  fi
  if [ -f "/etc/supervisor/conf.d/$SERVICE_NAME.conf" ] && grep -Fxq "$SERVICE_MARKER" "/etc/supervisor/conf.d/$SERVICE_NAME.conf"; then
    supervisorctl stop "$SERVICE_NAME" || die "cannot stop supervisor program $SERVICE_NAME"
    stop_unsupervised_agent
    supervisorctl remove "$SERVICE_NAME" || die "cannot remove supervisor program $SERVICE_NAME"
    rm -f "/etc/supervisor/conf.d/$SERVICE_NAME.conf"
  fi
  if [ -f "/etc/services.d/$SERVICE_NAME/run" ] && grep -Fxq "$SERVICE_MARKER" "/etc/services.d/$SERVICE_NAME/run"; then
    s6_service="/etc/services.d/$SERVICE_NAME"
    if [ -d "/run/service/$SERVICE_NAME" ]; then
      s6_service="/run/service/$SERVICE_NAME"
      grep -Fxq "$SERVICE_MARKER" "$s6_service/run" || die "refusing to stop an unrelated live s6 service"
    fi
    if [ "$s6_service" = "/run/service/$SERVICE_NAME" ] || [ -d "$s6_service/supervise" ]; then
      s6-svc -wD -T 30000 -d "$s6_service" || die "cannot stop s6 service $SERVICE_NAME"
    fi
    stop_unsupervised_agent
    rm -f "$s6_service/run" "/etc/services.d/$SERVICE_NAME/run"
    rmdir "/etc/services.d/$SERVICE_NAME" 2>/dev/null || true
  fi
  if [ "$HAVE_CRON" = 1 ]; then update_owned_cron; fi
  if [ -f "$DOCKER_DIR/.$AGENT_NAME-managed" ] && [ "$(cat "$DOCKER_DIR/.$AGENT_NAME-managed")" = "$SERVICE_NAME:$INSTALL_DIR" ]; then
    (cd "$DOCKER_DIR" && docker compose down) || die "cannot stop Docker Compose service $SERVICE_NAME"
    rm -f "$DOCKER_DIR/Dockerfile" "$DOCKER_DIR/compose.yaml" "$DOCKER_DIR/.dockerignore" "$DOCKER_DIR/$AGENT_NAME" "$DOCKER_DIR/.$AGENT_NAME-managed"
    rmdir "$DOCKER_DIR" 2>/dev/null || true
  fi
  if [ -f "$INSTALL_MARKER" ] && [ "$(cat "$INSTALL_MARKER")" = "$SERVICE_NAME:$INSTALL_DIR" ]; then
    stop_unsupervised_agent
    if [ -f "$CFG_DIR/install.json" ] && [ -x "$DEST" ]; then
      "$DEST" command unregister --config "$CFG" || die "cannot remove the registered terminal command"
    fi
    rm -f "$DEST" "$CFG" "$INSTALL_MARKER" "$CFG_DIR/install.json"
    rmdir "$BIN_DIR" "$CFG_DIR" 2>/dev/null || true
  fi
  say "  removed $DEST and $CFG"
  exit 0
fi


if [ -f "$INSTALL_MARKER" ]; then
  [ "$(cat "$INSTALL_MARKER")" = "$SERVICE_NAME:$INSTALL_DIR" ] || die "install directory belongs to another agent configuration
  marker : $INSTALL_MARKER
  says   : $(cat "$INSTALL_MARKER")
  wants  : $SERVICE_NAME:$INSTALL_DIR
  Re-run with the service name and install directory the marker records, or run this script with --uninstall first."
elif [ -e "$DEST" ] || [ -e "$CFG" ]; then
  die "refusing to overwrite existing files without an $AGENT_NAME ownership marker
  found  : $([ -e "$DEST" ] && printf '%s ' "$DEST")$([ -e "$CFG" ] && printf '%s' "$CFG")
  marker : $INSTALL_MARKER (absent)
  These are leftover files from an earlier install whose marker was removed. Delete them and re-run:
    rm -f '$DEST' '$CFG'"
fi

TX_DIR="$CFG_DIR/.polaris-agent-transaction"
remove_transaction() {
  rm -f "$TX_DIR/active" "$TX_DIR/state.tmp" "$TX_DIR/config" "$TX_DIR/binary"
  rmdir "$TX_DIR" || die "cannot remove transaction directory $TX_DIR"
}
recover_transaction() {
  [ -d "$TX_DIR" ] && [ ! -L "$TX_DIR" ] || die "invalid transaction directory: $TX_DIR"
  if [ ! -f "$TX_DIR/active" ]; then
    remove_transaction
    return
  fi
  [ -f "$INSTALL_MARKER" ] && [ "$(cat "$INSTALL_MARKER")" = "$SERVICE_NAME:$INSTALL_DIR" ] || die "transaction has no matching ownership marker"
  state=$(cat "$TX_DIR/active")
  case "$state" in
    present:present|present:absent|absent:present|absent:absent) ;;
    *) die "invalid installation transaction state" ;;
  esac
  case "$state" in present:*) [ -f "$TX_DIR/config" ] && [ ! -L "$TX_DIR/config" ] || die "transaction config backup is missing" ;; esac
  case "$state" in *:present) [ -f "$TX_DIR/binary" ] && [ ! -L "$TX_DIR/binary" ] || die "transaction binary backup is missing" ;; esac
  case "$state" in
    *:present)
      restore_bin=$(mktemp "$BIN_DIR/.polaris-restore.XXXXXX") || die "cannot stage binary recovery"
      cp -p "$TX_DIR/binary" "$restore_bin" && mv -f "$restore_bin" "$DEST" || { rm -f "$restore_bin"; die "cannot restore previous binary"; }
      ;;
    *:absent) rm -f "$DEST" || die "cannot remove unfinished binary" ;;
  esac
  case "$state" in
    present:*)
      restore_cfg=$(mktemp "$CFG_DIR/.config-restore.XXXXXX") || die "cannot stage configuration recovery"
      cp -p "$TX_DIR/config" "$restore_cfg" && mv -f "$restore_cfg" "$CFG" || { rm -f "$restore_cfg"; die "cannot restore previous configuration"; }
      ;;
    absent:*) rm -f "$CFG" || die "cannot remove unfinished configuration" ;;
  esac
  sync || die "cannot sync recovered installation"
  rm -f "$TX_DIR/active"
  sync || die "cannot sync recovery completion"
  remove_transaction
  say "  recovered previous installation"
}
if [ -e "$TX_DIR" ] || [ -L "$TX_DIR" ]; then recover_transaction; fi

[ -n "$ENDPOINT" ] || { [ -f "$CFG" ] && [ "$ENDPOINT_SET" = 0 ]; } || die "an endpoint is required; use --endpoint URL"
[ -z "$TOKEN" ] && { [ ! -f "$CFG" ] || [ "$TOKEN_SET" = 1 ]; } && { printf 'Agent token: '; read -r TOKEN || true; }
[ -z "$TOKEN" ] && [ ! -f "$CFG" ] && die "an Agent token is required"
[ "$MODE" = "auto" ] || [ "$MODE" = "system" ] || [ "$MODE" = "user" ] || [ "$MODE" = "manual" ] || [ "$MODE" = "docker" ] || die "mode must be system, user, manual, or docker"
[ "$MODE" != docker ] || [ "$AUTO_UPDATE" != 1 ] || die "automatic updates are disabled in Docker; rebuild and replace the image"
if [ "$HAVE_SYSTEMD" = 0 ] && [ "$HAVE_OPENRC" = 1 ] && [ "$IS_ROOT" = 1 ] && { [ "$MODE" = auto ] || [ "$MODE" = system ]; }; then
  command -v supervise-daemon >/dev/null 2>&1 || die "OpenRC requires supervise-daemon; install it before running the installer"
fi
for interval in "$SAMPLE_INTERVAL" "$REPORT_INTERVAL"; do
  [ -n "$interval" ] || continue
  case "$interval" in *[!0-9]*|0*) die "intervals must be positive integers without leading zeros" ;; esac
done

if [ "$HAVE_SYSTEMD" = 1 ] && [ "$IS_ROOT" = 1 ] && [ "$MODE" != user ]; then
  case "$DEST" in /home|/home/*|/root|/root/*|/run/user/*) die "systemd ProtectHome=true hides $DEST; choose a path outside /home, /root, and /run/user" ;; esac
  case "$CFG" in /home|/home/*|/root|/root/*|/run/user/*) die "systemd ProtectHome=true hides $CFG; choose a path outside /home, /root, and /run/user" ;; esac
fi

# This script runs under a POSIX shell, so a Windows host here means Git Bash,
# Cygwin or MSYS. The probe it would install is a Linux ELF, which that shell
# can download but the OS cannot execute - so send the operator to the
# PowerShell installer instead of leaving them with a file that will not run.
# 此脚本运行在 POSIX shell 中，因此 Windows 主机指的是 Git Bash、Cygwin 或 MSYS。
# 它们可以下载 Linux ELF Agent，但系统无法执行；应转用 PowerShell 安装器，
# 而不是留下无法运行的文件。
if [ "$OS" = "windows" ]; then
  die "this is a POSIX shell on Windows ($(uname -s)).
Use the PowerShell installer instead, from an elevated PowerShell:

  Download https://raw.githubusercontent.com/XingLingQAQ/Polaris-Agent/main/install.ps1
  Run it with -Endpoint URL -Token TOKEN."
fi

# ---------------------------------------------------------------------------
# 4. Fetch the binary
# 4. 下载二进制文件
# ---------------------------------------------------------------------------

if [ -z "$FETCH" ]; then
  say "→ no curl or wget; trying $PKG"
  case "$PKG" in
    apt-get) apt-get update -qq >/dev/null 2>&1 && apt-get install -y -qq curl >/dev/null 2>&1 ;;
    apk)     apk add --no-cache curl >/dev/null 2>&1 ;;
    dnf)     dnf install -y -q curl >/dev/null 2>&1 ;;
    yum)     yum install -y -q curl >/dev/null 2>&1 ;;
    zypper)  zypper -q install -y curl >/dev/null 2>&1 ;;
    pacman)  pacman -S --noconfirm --quiet curl >/dev/null 2>&1 ;;
  esac
  command -v curl >/dev/null 2>&1 && FETCH="curl"
  command -v wget >/dev/null 2>&1 && [ -z "$FETCH" ] && FETCH="wget"
fi
[ -z "$FETCH" ] && die "cannot download: no curl, no wget, and could not install one.
Install curl by hand and re-run, or copy the binary to $DEST yourself."

TMP_DIR=$(mktemp -d "${TMPDIR:-/tmp}/polaris-agent.XXXXXX") || die "cannot create private temporary directory"
TMP="$TMP_DIR/binary"
fetch() {
  case "$FETCH" in
    curl) curl -fsSL "$1" -o "$2" ;;
    wget) wget -q -O "$2" "$1" ;;
    busybox-wget) busybox wget -q -O "$2" "$1" ;;
  esac
}
manifest_string() {
  sed -n 's/.*"'"$1"'"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p'
}
manifest_number() {
  sed -n 's/.*"'"$1"'"[[:space:]]*:[[:space:]]*\([0-9][0-9]*\)[[:space:]]*[,}].*/\1/p'
}

SHA_CMD=""
if command -v sha256sum >/dev/null 2>&1; then SHA_CMD="sha256sum"
elif command -v shasum >/dev/null 2>&1; then SHA_CMD="shasum -a 256"
elif command -v openssl >/dev/null 2>&1; then SHA_CMD="openssl dgst -sha256"
fi
[ -n "$SHA_CMD" ] || die "download verification requires sha256sum, shasum, or openssl"

RELEASE_REPOSITORY="XingLingQAQ/Polaris-Agent"
RELEASE_BASE="https://github.com/$RELEASE_REPOSITORY/releases"
MANIFEST_URL="$RELEASE_BASE/latest/download/manifest.json"
MANIFEST_TMP="$TMP_DIR/manifest"
say "-> checking the latest stable release"
fetch "$MANIFEST_URL" "$MANIFEST_TMP" || die "cannot read the latest Agent release. Check GitHub access from this machine and that a stable release includes manifest.json."
[ "$(wc -c < "$MANIFEST_TMP" | tr -d '[:space:]')" -le 65536 ] || die "release manifest is too large"
MANIFEST_JSON=$(tr -d '\n\r' < "$MANIFEST_TMP")
MANIFEST_ROOT=$(printf '%s' "$MANIFEST_JSON" | sed 's/"platforms"[[:space:]]*:[[:space:]]*\[.*\]/"platforms":[]/')
RELEASE_VERSION=$(printf '%s' "$MANIFEST_ROOT" | manifest_string version)
RELEASE_TAG=$(printf '%s' "$MANIFEST_ROOT" | manifest_string tag)
[ "$(printf '%s' "$MANIFEST_ROOT" | manifest_string repository)" = "$RELEASE_REPOSITORY" ] || die "release manifest repository does not match $RELEASE_REPOSITORY"
printf '%s' "$RELEASE_VERSION" | grep -Eq '^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$' || die "release manifest has no valid stable version"
[ "$RELEASE_TAG" = "v$RELEASE_VERSION" ] || die "release manifest tag does not match its version"
RELEASE_ENTRY=$(printf '%s' "$MANIFEST_JSON" | tr '{' '\n' | grep -E '"key"[[:space:]]*:[[:space:]]*"'"$DETECTED_PLATFORM"'"' || true)
[ "$(printf '%s\n' "$RELEASE_ENTRY" | grep -c . || true)" -eq 1 ] || die "release manifest has no unique build for $DETECTED_PLATFORM"
RELEASE_FILE="$AGENT_NAME-$RELEASE_VERSION-$DETECTED_PLATFORM"
[ "$(printf '%s' "$RELEASE_ENTRY" | manifest_string file)" = "$RELEASE_FILE" ] || die "release manifest filename does not match $DETECTED_PLATFORM"
[ "$(printf '%s' "$RELEASE_ENTRY" | manifest_string version)" = "$RELEASE_VERSION" ] || die "release build version does not match the manifest"
EXPECTED_SHA=$(printf '%s' "$RELEASE_ENTRY" | manifest_string sha256)
printf '%s' "$EXPECTED_SHA" | grep -Eq '^[a-fA-F0-9]{64}$' || die "release manifest has no valid SHA-256 for $DETECTED_PLATFORM"
EXPECTED_SIZE=$(printf '%s' "$RELEASE_ENTRY" | manifest_number size)
printf '%s' "$EXPECTED_SIZE" | grep -Eq '^[1-9][0-9]{0,7}$' || die "release manifest has no valid size for $DETECTED_PLATFORM"
[ "$EXPECTED_SIZE" -le 67108864 ] || die "release binary is too large"

# Pin the asset to the manifest version, even if latest changes mid-install.
URL="$RELEASE_BASE/download/$RELEASE_TAG/$RELEASE_FILE"
say "  version     : $RELEASE_VERSION"
say "-> downloading $URL"
fetch "$URL" "$TMP" || die "download failed for $DETECTED_PLATFORM. Check GitHub access from this machine and the release asset: $URL"
[ "$(wc -c < "$TMP" | tr -d '[:space:]')" = "$EXPECTED_SIZE" ] || die "downloaded binary size does not match the release manifest"

# 只用 POSIX 选项：BSD 的 head 没有 -c，od 的 -N 与 -A 简写在各平台也不一致。
# 先把前四个字节落到临时文件，再用 od 读取。
# POSIX options only: BSD head has no -c, and od's -N / -A shorthands differ by platform.
# Copy the first four bytes to a temporary file, then read those with od.
dd if="$TMP" of="$TMP.magic" bs=4 count=1 2>/dev/null || die "cannot read the downloaded release asset"
# od 用不等量的空格分隔字节，先压成单空格再比较。
# od separates bytes with varying amounts of whitespace, so collapse it before comparing.
magic=$(od -A n -t x1 "$TMP.magic" 2>/dev/null | tr -s '[:space:]' ' ' | sed 's/^ *//;s/ *$//')
case "$magic" in
  'cf fa ed fe'|'fe ed fa cf'|'ca fe ba be') [ "$OS" = darwin ] && head_is=mach-o ;;
esac
case "$magic" in
  '7f 45 4c 46') head_is=elf ;;
  '4d 5a'*) head_is=pe ;;
esac
[ -n "${head_is:-}" ] || die "the downloaded release asset is not an executable for $DETECTED_PLATFORM (magic: ${magic:-unreadable})"
ACTUAL_SHA=$($SHA_CMD "$TMP" 2>/dev/null | grep -oE '[a-fA-F0-9]{64}' | head -n 1 | tr 'A-F' 'a-f')
EXPECTED_SHA=$(printf '%s' "$EXPECTED_SHA" | tr 'A-F' 'a-f')
if [ "$ACTUAL_SHA" != "$EXPECTED_SHA" ]; then
  die "sha256 mismatch for $DETECTED_PLATFORM
  expected: $EXPECTED_SHA
  actual:   ${ACTUAL_SHA:-none}
The downloaded file does not match the release manifest; refusing to install it."
fi
say "  verified    : sha256 $ACTUAL_SHA"

# ---------------------------------------------------------------------------
# 5. Config
# 5. 配置
# ---------------------------------------------------------------------------

umask 077
json_escape() {
  printf '%s' "$1" | LC_ALL=C od -An -tu1 | LC_ALL=C awk '{ for (i=1; i<=NF; i++) { n=$i+0; if (n==34 || n==92) printf "%c%c", 92, n; else if (n==10) printf "%c%c", 92, 110; else if (n==13) printf "%c%c", 92, 114; else if (n==9) printf "%c%c", 92, 116; else if (n<32 || n==127) { printf "%c", 92; printf "u%04x", n } else printf "%c", n } }'
}
CFG_NEW=$(mktemp "$CFG_DIR/.config.XXXXXX") || die "cannot stage config in $CFG_DIR"
  printf '{
  "endpoint": "%s",
  "token": "%s"' "$(json_escape "$ENDPOINT")" "$(json_escape "$TOKEN")" > "$CFG_NEW"
if [ -n "$SAMPLE_INTERVAL" ]; then printf ',
  "sample_interval": %s' "$SAMPLE_INTERVAL" >> "$CFG_NEW"
elif [ ! -f "$CFG" ]; then printf ',
  "sample_interval": 5' >> "$CFG_NEW"; fi
if [ -n "$REPORT_INTERVAL" ]; then printf ',
  "report_interval": %s' "$REPORT_INTERVAL" >> "$CFG_NEW"; fi

for pair in "include_nics:$INCLUDE_NICS" "exclude_nics:$EXCLUDE_NICS" "include_mounts:$INCLUDE_MOUNTS" "exclude_mounts:$EXCLUDE_MOUNTS"; do
  key=${pair%%:*}; value=${pair#*:}
  [ -n "$value" ] || continue
  escaped=$(json_escape "$value" | sed 's/,/","/g')
  printf ',
  "%s": ["%s"]' "$key" "$escaped" >> "$CFG_NEW"
done
if [ -n "$AUTO_UPDATE" ]; then printf ',
  "auto_update": %s' "$([ "$AUTO_UPDATE" = 1 ] && echo true || echo false)" >> "$CFG_NEW"; fi
# service_tier is filled in by section 6, once the host's persistence
# mechanism is known. It is written here as a placeholder so the JSON stays
# one object: rewriting a finished file is how a half-written config happens
# when a later step dies.
# service_tier 在第 6 节确定主机保活机制后填写。此处先写占位符以保持单个 JSON 对象；
# 重写完整文件时若后续步骤失败，可能留下写到一半的配置。
printf ',
  "service_tier": "C"' >> "$CFG_NEW"
printf '
}
' >> "$CFG_NEW"
if [ -f "$CFG" ]; then
  command -v python3 >/dev/null 2>&1 || { rm -f "$CFG_NEW" "$TMP"; die "python3 is required to preserve the existing config during upgrade"; }
  CFG_MERGED=$(mktemp "$CFG_DIR/.config-merged.XXXXXX") || { rm -f "$CFG_NEW"; die "cannot stage merged config"; }
  if ! EFFECTIVE_AUTO_UPDATE=$(python3 - "$CFG" "$CFG_NEW" "$CFG_MERGED" "$ENDPOINT_SET" "$TOKEN_SET" <<'PY'
import json, os, sys
with open(sys.argv[1], encoding="utf-8") as f: saved = json.load(f)
with open(sys.argv[2], encoding="utf-8") as f: update = json.load(f)
if not isinstance(saved, dict): raise ValueError("config must be an object")
allowed = {"endpoint", "token", "sample_interval", "report_interval", "include_nics", "exclude_nics", "include_mounts", "exclude_mounts", "insecure", "auto_update", "collect_public_ip", "collect_geo", "collect_system_meta", "collect_interfaces", "collect_mounts", "collect_processes", "allow_probes", "allow_commands", "collect_gpus", "collect_sensors", "collect_containers", "container_socket", "log_file", "runtime_revision", "service_tier"}
if (saved.keys() | update.keys()) - allowed: raise ValueError("configuration contains unsupported fields")
if sys.argv[4] != "1": update["endpoint"] = saved.get("endpoint", update["endpoint"])
if sys.argv[5] != "1" and "token" in update: update["token"] = saved.get("token", update["token"])
saved.update(update)
sample = saved.get("sample_interval", 5)
if type(sample) is not int or not 1 <= sample <= 1800:
    raise ValueError("require 1 <= sample <= report <= 1800")
report = saved.get("report_interval", max(60, sample))
if type(report) is not int or not sample <= report <= 1800:
    raise ValueError("require 1 <= sample <= report <= 1800")
if not isinstance(saved.get("endpoint"), str) or not saved["endpoint"] or not (isinstance(saved.get("token"), str) and saved["token"]):
    raise ValueError("endpoint and Agent token must be nonempty strings")
auto_update = saved.get("auto_update", False)
if not isinstance(auto_update, bool): raise ValueError("auto_update must be a boolean")
for key in ("collect_public_ip", "collect_geo", "collect_system_meta", "collect_interfaces", "collect_mounts", "collect_processes", "allow_probes", "allow_commands", "collect_gpus", "collect_sensors", "collect_containers"):
    if saved.get(key) is not None and not isinstance(saved[key], bool): raise ValueError(f"{key} must be a boolean or null")
socket = saved.get("container_socket")
if socket is not None and (not isinstance(socket, str) or len(socket.encode("utf-8")) > 4096 or any(ord(c) < 32 or 127 <= ord(c) <= 159 for c in socket)): raise ValueError("container_socket must be a string without control characters")
with open(sys.argv[3], "w", encoding="utf-8") as f:
    json.dump(saved, f, indent=2); f.write("\n"); f.flush(); os.fsync(f.fileno())
print("1" if auto_update else "0")
PY
  ); then rm -f "$CFG_NEW" "$CFG_MERGED" "$TMP"; die "existing config is invalid or has invalid intervals; refusing to overwrite it"; fi
  rm -f "$CFG_NEW"
  CFG_NEW="$CFG_MERGED"
else
  EFFECTIVE_SAMPLE="${SAMPLE_INTERVAL:-5}"
  EFFECTIVE_REPORT="${REPORT_INTERVAL:-$EFFECTIVE_SAMPLE}"
  if [ -z "$REPORT_INTERVAL" ] && [ "$EFFECTIVE_REPORT" -lt 60 ]; then EFFECTIVE_REPORT=60; fi
  [ "$EFFECTIVE_SAMPLE" -ge 1 ] && [ "$EFFECTIVE_REPORT" -ge "$EFFECTIVE_SAMPLE" ] && [ "$EFFECTIVE_REPORT" -le 1800 ] || die "require 1 <= sample <= report <= 1800"
  EFFECTIVE_AUTO_UPDATE="${AUTO_UPDATE:-0}"
fi
[ "$MODE" != docker ] || [ "$EFFECTIVE_AUTO_UPDATE" != 1 ] || die "automatic updates are disabled in Docker; rebuild and replace the image"
chmod 600 "$CFG_NEW"
BIN_NEW=$(mktemp "$BIN_DIR/.polaris-agent.XXXXXX") || die "cannot stage binary in $BIN_DIR"
cp "$TMP" "$BIN_NEW" && chmod 755 "$BIN_NEW" || { rm -f "$BIN_NEW"; die "cannot stage binary"; }
if [ ! -f "$INSTALL_MARKER" ]; then
  printf '%s:%s
' "$SERVICE_NAME" "$INSTALL_DIR" > "$INSTALL_MARKER"
  chmod 600 "$INSTALL_MARKER"
  sync || die "cannot sync installation marker"
fi
mkdir -m 700 "$TX_DIR" || die "cannot create installation transaction"
TX_PREPARING=1
config_state=absent
binary_state=absent
if [ -f "$CFG" ]; then
  cp -p "$CFG" "$TX_DIR/config" || die "cannot back up config"
  config_state=present
fi
if [ -f "$DEST" ]; then
  cp -p "$DEST" "$TX_DIR/binary" || die "cannot back up binary"
  binary_state=present
fi
printf '%s:%s
' "$config_state" "$binary_state" > "$TX_DIR/state.tmp"
sync || die "cannot sync installation backups"
mv "$TX_DIR/state.tmp" "$TX_DIR/active"
TX_PREPARING=0
sync || die "cannot sync installation transaction"
if ! mv -f "$CFG_NEW" "$CFG"; then
  recover_transaction
  die "cannot replace config; previous installation restored"
fi
if ! mv -f "$BIN_NEW" "$DEST"; then
  recover_transaction
  die "cannot replace binary; previous configuration restored"
fi
sync || die "cannot sync installed files; rerun the installer to restore the previous installation"
rm -f "$TX_DIR/active"
sync || die "cannot sync installation completion"
remove_transaction
say "  installed $DEST"
printf '%s:%s
' "$SERVICE_NAME" "$INSTALL_DIR" > "$INSTALL_MARKER"
chmod 600 "$INSTALL_MARKER"
say "  wrote $CFG (mode 600 - it holds the token)"

RUN="\"$DEST\" run --config \"$CFG\""

check_unit_paths() {
  if printf '%s\n' "$DEST" "$CFG" | LC_ALL=C grep -Eq '[^A-Za-z0-9._/ -]'; then
    die "service paths contain characters unsupported by systemd unit quoting"
  fi
}

# ---------------------------------------------------------------------------
# 6. Keep it alive, with the best mechanism this host has
# 6. 使用主机提供的最佳机制保活
# ---------------------------------------------------------------------------

set_service_tier() {
  # Rewrite the placeholder written in section 5. sed on a single line of a
  # file this script itself just wrote; the alternative (python3) is not
  # guaranteed on a minimal host, and the merge path below already requires it
  # only when an existing config is being preserved.
  # 重写第 5 节写入的占位符。对本脚本刚写出的文件使用单行 sed；
  # 精简主机不一定有 python3，下方合并路径仅在保留现有配置时才需要它。
  new=$(mktemp "$CFG_DIR/.config-tier.XXXXXX") || die "cannot stage config update in $CFG_DIR"
  sed 's/"service_tier": "[A-Za-z]*"/"service_tier": "'"$1"'"/' "$CFG" > "$new" || { rm -f "$new"; die "cannot rewrite service_tier"; }
  chmod 600 "$new"
  mv -f "$new" "$CFG" || { rm -f "$new"; die "cannot replace service configuration"; }
}

TIER=""
NOTE=""
SERVICE_MANAGER="manual"

if [ "$MODE" = "manual" ]; then
  SERVICE_MANAGER="manual"
  TIER="C"
  set_service_tier "$TIER"
  NOTE="manual mode selected; run $RUN in the foreground"
elif [ "$MODE" = "docker" ]; then
  SERVICE_MANAGER="docker"
  [ "$OS" = "linux" ] || die "Docker mode requires a Linux probe build"
  if [ -e "$DOCKER_DIR" ]; then
    [ -f "$DOCKER_DIR/.$AGENT_NAME-managed" ] && [ "$(cat "$DOCKER_DIR/.$AGENT_NAME-managed")" = "$SERVICE_NAME:$INSTALL_DIR" ] || die "Docker output directory is not owned by this agent: $DOCKER_DIR"
  else
    mkdir -m 700 "$DOCKER_DIR"
    printf '%s:%s
' "$SERVICE_NAME" "$INSTALL_DIR" > "$DOCKER_DIR/.$AGENT_NAME-managed"
  fi
  cat > "$DOCKER_DIR/Dockerfile" <<DOCKERFILE
FROM alpine:3.20
COPY $AGENT_NAME /usr/local/bin/$AGENT_NAME
ENTRYPOINT ["/usr/local/bin/$AGENT_NAME", "run", "--config", "/etc/$AGENT_NAME/config.json"]
DOCKERFILE
  cp "$DEST" "$DOCKER_DIR/$AGENT_NAME"
  cfg_source=$(printf '%s' "$CFG_DIR" | sed 's/\\/\\\\/g; s/"/\\"/g; s/[$]/$$/g')
  cfg_mount="        source: \"$cfg_source\"
        target: /etc/$AGENT_NAME"
  cfg_read_only=""
  cat > "$DOCKER_DIR/compose.yaml" <<COMPOSE
services:
  $SERVICE_NAME:
    build: .
    restart: unless-stopped
    volumes:
      - type: bind
$cfg_mount
$cfg_read_only
COMPOSE
  printf 'config.json
' > "$DOCKER_DIR/.dockerignore"
  quoted_docker_dir=$(printf '%s' "$DOCKER_DIR" | sed "s/'/'\\\\''/g")
  docker_command="cd '$quoted_docker_dir' && docker compose up -d --build"
  say "run: $docker_command"
  command -v docker >/dev/null 2>&1 || die "Docker was not found. Run the printed command after installing Docker Compose v2."
  # The container bind-mounts this same config, so the tier must be right
  # before the container starts reading it.
  # 容器绑定挂载同一份配置，所以必须在容器开始读取前设置正确的 tier。
  TIER="A"
  set_service_tier "$TIER"
  (cd "$DOCKER_DIR" && docker compose up -d --build) || die "Docker Compose failed; generated files remain in $DOCKER_DIR"
  NOTE="local Docker image built; container metrics describe its namespace; awaiting first server report"
elif [ "$MODE" = "user" ] && [ "$HAVE_SYSTEMD" = 1 ]; then
  SERVICE_MANAGER="systemd"
  [ "$EFFECTIVE_AUTO_UPDATE" = 0 ] || [ -w "$BIN_DIR" ] || die "automatic updates need write access to $BIN_DIR for the user service"
  check_unit_paths
  user_unit="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/$SERVICE_NAME.service"
  [ ! -e "$user_unit" ] || grep -Fxq "$SERVICE_MARKER" "$user_unit" || die "refusing to overwrite existing user service"
  mkdir -p "${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
  cat > "$user_unit" <<UNIT
$SERVICE_MARKER
[Unit]
Description=Uptime Polaris Agent ($SERVICE_NAME)
After=network-online.target
[Service]
ExecStart=$RUN
Restart=always
[Install]
WantedBy=default.target
UNIT
  systemctl --user daemon-reload
  set_service_tier "A"
  systemctl --user enable "$SERVICE_NAME"
  systemctl --user restart "$SERVICE_NAME" || die "cannot start or restart the user service $SERVICE_NAME"
  TIER="A"
  if command -v loginctl >/dev/null 2>&1 && loginctl show-user "$(id -un)" -p Linger 2>/dev/null | grep -q 'Linger=yes'; then
    NOTE="registered as a user systemd service with lingering enabled"
  else
    NOTE="registered as a user systemd service; it stops after logout unless lingering is enabled"
  fi
elif [ "$OS" = "darwin" ] && { [ "$MODE" = "user" ] || [ "$MODE" = "system" ] || [ "$MODE" = "auto" ]; }; then
  SERVICE_MANAGER="launchd"
  if [ "$MODE" = "system" ] || { [ "$MODE" = "auto" ] && [ "$IS_ROOT" = 1 ]; }; then
    [ "$IS_ROOT" = 1 ] || die "macOS system mode requires administrator rights"
    PLIST_DIR="/Library/LaunchDaemons"
    DOMAIN="system"
  else
    PLIST_DIR="$HOME/Library/LaunchAgents"
    DOMAIN="gui/$(id -u)"
  fi
  PLIST="$PLIST_DIR/$SERVICE_NAME.plist"
  [ ! -e "$PLIST" ] || grep -Fxq "<!-- $SERVICE_MARKER -->" "$PLIST" || die "refusing to overwrite unrelated launchd job"
  mkdir -p "$PLIST_DIR"
  PLIST_NEW=$(mktemp "$PLIST_DIR/.$SERVICE_NAME.XXXXXX") || die "cannot stage launchd job"
  xml_escape() { printf '%s' "$1" | sed 's/&/\&amp;/g; s/</\&lt;/g; s/>/\&gt;/g'; }
  cat > "$PLIST_NEW" <<PLISTEOF
<?xml version="1.0" encoding="UTF-8"?>
<!-- $SERVICE_MARKER -->
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>$(xml_escape "$SERVICE_NAME")</string>
<key>ProgramArguments</key><array><string>$(xml_escape "$DEST")</string><string>run</string><string>--config</string><string>$(xml_escape "$CFG")</string></array>
<key>StandardOutPath</key><string>$(xml_escape "$LOG_PATH")</string>
<key>StandardErrorPath</key><string>$(xml_escape "$LOG_PATH")</string>
<key>RunAtLoad</key><true/><key>KeepAlive</key><true/>
</dict></plist>
PLISTEOF
  PLIST_OLD=""
  if [ -f "$PLIST" ]; then
    PLIST_OLD=$(mktemp "$PLIST_DIR/.$SERVICE_NAME.previous.XXXXXX") || die "cannot back up launchd job"
    cp -p "$PLIST" "$PLIST_OLD" || die "cannot back up launchd job"
  fi
  set_service_tier "A"
  JOB_WAS_LOADED=0
  if [ -n "$PLIST_OLD" ] && launchctl print "$DOMAIN/$SERVICE_NAME" >/dev/null 2>&1; then
    if ! launchctl bootout "$DOMAIN" "$PLIST"; then
      rm -f "$PLIST_OLD"
      die "cannot stop the existing launchd job $SERVICE_NAME"
    fi
    JOB_WAS_LOADED=1
  fi
  if ! mv -f "$PLIST_NEW" "$PLIST"; then
    [ "$JOB_WAS_LOADED" = 0 ] || launchctl bootstrap "$DOMAIN" "$PLIST" || warn "cannot restart the previous launchd job"
    [ -z "$PLIST_OLD" ] || rm -f "$PLIST_OLD"
    die "cannot replace the launchd job $SERVICE_NAME"
  fi
  if ! launchctl bootstrap "$DOMAIN" "$PLIST"; then
    if [ -n "$PLIST_OLD" ]; then
      mv -f "$PLIST_OLD" "$PLIST" || die "cannot restore the previous launchd job; backup: $PLIST_OLD"
      [ "$JOB_WAS_LOADED" = 0 ] || launchctl bootstrap "$DOMAIN" "$PLIST" || warn "cannot restart the previous launchd job"
    else
      rm -f "$PLIST"
    fi
    die "cannot start the launchd job $SERVICE_NAME; check $PLIST"
  fi
  [ -z "$PLIST_OLD" ] || rm -f "$PLIST_OLD"
  TIER="A"
  NOTE="registered with launchd ($DOMAIN)"
elif [ "$MODE" = "system" ] && [ "$HAVE_SYSTEMD" = 0 ] && [ "$HAVE_OPENRC" = 0 ] && [ "$HAVE_SUPERVISORD" = 0 ] && [ "$HAVE_S6" = 0 ]; then
  die "system mode requires a supported service manager; use manual mode on this host"
elif [ "$MODE" = "user" ] && [ "$HAVE_SYSTEMD" = 0 ]; then
  die "user mode currently requires Linux systemd --user"
elif [ "$HAVE_SYSTEMD" = 1 ] && [ "$IS_ROOT" = 1 ]; then
  SERVICE_MANAGER="systemd"
  check_unit_paths
  [ ! -e "/etc/systemd/system/$SERVICE_NAME.service" ] || grep -Fxq "$SERVICE_MARKER" "/etc/systemd/system/$SERVICE_NAME.service" || die "refusing to overwrite existing service"
  cat > "/etc/systemd/system/$SERVICE_NAME.service" <<UNIT
$SERVICE_MARKER
[Unit]
Description=Uptime Polaris Agent ($SERVICE_NAME)
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
ExecStart=$RUN
Restart=always
RestartSec=5
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
PrivateTmp=true
ReadWritePaths=/run "$BIN_DIR" "$CFG_DIR"

[Install]
WantedBy=multi-user.target
UNIT
  systemctl daemon-reload >/dev/null 2>&1 || true
  # Write the expected tier first: the process may start and read its config
  # before the is-active check below can decide anything.
  # 先写入预期 tier：进程可能在下方 is-active 检查作出判断前启动并读取配置。
  set_service_tier "A"
  systemctl enable "$SERVICE_NAME" >/dev/null 2>&1 || die "cannot enable systemd service $SERVICE_NAME"
  systemctl restart "$SERVICE_NAME" || die "cannot start or restart systemd service $SERVICE_NAME; check journalctl -u $SERVICE_NAME"
  if systemctl is-active "$SERVICE_NAME" >/dev/null 2>&1; then
    TIER="A"
    NOTE="systemd service is running and will start on boot"
  else
    die "systemd service $SERVICE_NAME did not stay active; check journalctl -u $SERVICE_NAME"
  fi

elif [ "$HAVE_OPENRC" = 1 ] && [ "$IS_ROOT" = 1 ]; then
  SERVICE_MANAGER="openrc"
  LOG_PATH="/var/log/$SERVICE_NAME.log"
  [ ! -e "/etc/init.d/$SERVICE_NAME" ] || grep -Fxq "$SERVICE_MARKER" "/etc/init.d/$SERVICE_NAME" || die "refusing to overwrite existing service"
  if [ -e "/etc/init.d/$SERVICE_NAME" ]; then
    rc-service "$SERVICE_NAME" stop || die "cannot stop the existing OpenRC service $SERVICE_NAME"
  fi
  cat > "/etc/init.d/$SERVICE_NAME" <<UNIT
#!/sbin/openrc-run
$SERVICE_MARKER
name="$AGENT_NAME"
command="\\"$DEST\\""
command_args="run --config \\"$CFG\\""
supervisor="supervise-daemon"
pidfile="/run/$SERVICE_NAME.pid"
retry="TERM/30/KILL/5"
respawn_delay=5
respawn_max=0
output_log="$LOG_PATH"
error_log="$LOG_PATH"
depend() { need net; after firewall; }
UNIT
  chmod 755 "/etc/init.d/$SERVICE_NAME"
  rc-update add "$SERVICE_NAME" default >/dev/null 2>&1 || die "cannot enable OpenRC service $SERVICE_NAME"
  set_service_tier "A"
  rc-service "$SERVICE_NAME" start || die "cannot start OpenRC service $SERVICE_NAME"
  rc-service "$SERVICE_NAME" status >/dev/null 2>&1 || die "OpenRC service $SERVICE_NAME did not stay active; check $LOG_PATH"
  TIER="A"
  NOTE="OpenRC supervises the Agent, restarts it after exit, and starts it on boot"

elif [ "$HAVE_SUPERVISORD" = 1 ] && [ "$IS_ROOT" = 1 ]; then
  SERVICE_MANAGER="supervisord"
  # Container with a supervisor. This is the good case inside a container:
  # supervisord restarts the probe if it dies, and supervisord itself is
  # started by the image, so the probe comes back when the container does.
  # 容器中有管理器时的优选方案：supervisord 在 Agent 退出后重启它，
  # 镜像会启动 supervisord，因此容器重启时 Agent 也会恢复。
  mkdir -p /etc/supervisor/conf.d
  [ ! -e "/etc/supervisor/conf.d/$SERVICE_NAME.conf" ] || grep -Fxq "$SERVICE_MARKER" "/etc/supervisor/conf.d/$SERVICE_NAME.conf" || die "refusing to overwrite existing supervisor program"
  cat > "/etc/supervisor/conf.d/$SERVICE_NAME.conf" <<UNIT
$SERVICE_MARKER
[program:$SERVICE_NAME]
command=$RUN
autostart=true
autorestart=true
startsecs=5
redirect_stderr=true
stdout_logfile=$LOG_PATH
stdout_logfile_maxbytes=5MB
stdout_logfile_backups=2
UNIT
  supervisorctl reread >/dev/null 2>&1 || die "cannot reread supervisor configuration"
  set_service_tier "A"
  supervisorctl update >/dev/null 2>&1 || die "cannot update supervisor configuration"
  supervisorctl restart "$SERVICE_NAME" || die "cannot restart supervisor program $SERVICE_NAME"
  TIER="A"
  NOTE="registered with supervisord - it restarts the probe if it exits, and the image starts supervisord"

elif [ "$HAVE_S6" = 1 ] && [ "$IS_ROOT" = 1 ]; then
  SERVICE_MANAGER="s6"
  mkdir -p "/etc/services.d/$SERVICE_NAME"
  [ ! -e "/etc/services.d/$SERVICE_NAME/run" ] || grep -Fxq "$SERVICE_MARKER" "/etc/services.d/$SERVICE_NAME/run" || die "refusing to overwrite existing s6 service"
  cat > "/etc/services.d/$SERVICE_NAME/run" <<UNIT
#!/bin/sh
$SERVICE_MARKER
exec $RUN --log-file "$LOG_PATH"
UNIT
  chmod 755 "/etc/services.d/$SERVICE_NAME/run"
  TIER="A"
  set_service_tier "$TIER"
  if [ -d "/run/service/$SERVICE_NAME" ] && command -v s6-svc >/dev/null 2>&1; then
    [ ! -e "/run/service/$SERVICE_NAME/run" ] || grep -Fxq "$SERVICE_MARKER" "/run/service/$SERVICE_NAME/run" || die "refusing to overwrite existing live s6 service"
    live_run=$(mktemp "/run/service/$SERVICE_NAME/.run.XXXXXX") || die "cannot stage live s6 service"
    if ! cp "/etc/services.d/$SERVICE_NAME/run" "$live_run" || ! chmod 755 "$live_run" || ! mv -f "$live_run" "/run/service/$SERVICE_NAME/run"; then
      rm -f "$live_run"
      die "cannot update live s6 service $SERVICE_NAME"
    fi
    s6-svc -r "/run/service/$SERVICE_NAME" || die "cannot restart s6 service $SERVICE_NAME"
    NOTE="registered with s6-overlay - it will run the probe and restart it"
  else
    warn "s6 service directory is unavailable; restart the container to apply this installation"
    NOTE="registered with s6-overlay; restart the container to apply the installation"
  fi

elif [ "$HAVE_CRON" = 1 ] && [ "$HAVE_SYSTEMD" = 0 ] && [ "$IN_CONTAINER" = 0 ]; then
  SERVICE_MANAGER="cron"
  # Only outside a container: crond inside one is usually not running at all,
  # and even when it is, @reboot fires on the *container's* boot which is not
  # a thing that happens again.
  # 仅在容器外使用：容器内 crond 通常未运行；即使运行，@reboot 也是
  # 在容器启动时触发，而容器本身不会再次经历这种启动。
  update_owned_cron "@reboot $RUN >/dev/null 2>&1 $CRON_MARKER"
  TIER="B"
  set_service_tier "B"
  stop_unsupervised_agent
  nohup "$DEST" run --config "$CFG" >>"$LOG_PATH" 2>&1 &
  NOTE="started now, and a crontab @reboot entry will start it after a reboot"
fi

if [ -z "$TIER" ]; then
  # Nothing here supervises anything. Start it detached and be honest: this
  # survives the shell exiting, and nothing else.
  # 此处没有管理器；分离启动只能保证进程在 shell 退出后继续运行。
  stop_unsupervised_agent
  nohup "$DEST" run --config "$CFG" >>"$LOG_PATH" 2>&1 &
  sleep 2
  if pgrep -f "$DEST" >/dev/null 2>&1; then
    TIER="C"
    set_service_tier "$TIER"
  if [ "$OS" = darwin ]; then
    NOTE="installed without launchd persistence; start manually with: $RUN"
  elif [ "$IS_ROOT" = 0 ]; then
    NOTE="started in the background; no user service manager was available, so it will NOT return after restart"
  else
    NOTE="started in the background; it will NOT come back after this host or container restarts"
  fi
  else
    TIER="D"
    set_service_tier "$TIER"
    NOTE="failed to stay running - run it by hand to see why: $RUN"
  fi
fi

# ---------------------------------------------------------------------------
# 7. Register command and report installation
# 7. 注册命令并报告安装信息
# ---------------------------------------------------------------------------

scope="user"
[ "$IS_ROOT" = 0 ] || scope="system"
[ "$MODE" != user ] || scope="user"
SERVICE_EXTRA_PATH="$DOCKER_DIR/compose.yaml"
if [ "$SERVICE_MANAGER" = launchd ]; then SERVICE_EXTRA_PATH="$PLIST"; fi
set -- record-installation --config "$CFG" --manager "$SERVICE_MANAGER" --service-name "$SERVICE_NAME" --scope "$scope" --mode "$MODE" --log-path "$LOG_PATH" --extra-path "$SERVICE_EXTRA_PATH" --user-id "$(id -u)"
if [ -n "$INSTALL_DIR" ]; then set -- "$@" --install-dir "$INSTALL_DIR"; fi
"$DEST" "$@" || die "cannot save installation information"
if [ "$REGISTER_COMMAND" = 1 ]; then
  "$DEST" command register --config "$CFG" --scope "$scope" || die "cannot register the terminal command; use --no-register-command to skip registration"
fi
if [ "$MODE" = manual ]; then
  say "run: $RUN"
elif [ "$REGISTER_COMMAND" = 1 ]; then
  say "manage: pa status | restart | logs -f"
else
  say "status: "$DEST" status --config "$CFG""
fi

sleep 1
if [ "$MODE" = manual ]; then
  :
elif pgrep -f "$DEST" >/dev/null 2>&1; then
  say ""
  say "process is running ($DEST); awaiting first report from the server"
else
  say ""
  warn "! probe does not appear to be running"
fi

say ""
say "persistence: tier $TIER"
say "  $NOTE"
case "$TIER" in
  C)
    say ""
    say "  This host has no service manager the installer can use, so the probe"
    say "  runs unsupervised. To keep it running after a restart, do one of:"
    say "    - run it as a container with 'restart: always' / --restart always"
    say "    - give it a supervisor (supervisord, s6) in the image"
    say "    - re-run this installer as root on a host with systemd"
    ;;
  D)
    say ""
    say "  Start it by hand to see the error:"
    say "    $RUN"
    ;;
esac
say ""
if [ "$REGISTER_COMMAND" = 1 ]; then
  if [ "$MODE" = manual ]; then say "run: pa run"; else
    say "status: pa status"
    say "restart: pa restart"
    say "logs: pa logs -f"
  fi
else
  say "program: $DEST"
  say "configuration: $CFG"
fi
say "remove: sh install.sh --uninstall"
}
