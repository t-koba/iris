#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo_root="$(cd "$script_dir/.." && pwd)"
# Keep the selected toolchain and cache when isolating SSH trust in HOME.
export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"

bytes="${IRIS_PERF_BYTES:-67108864}"
small_files="${IRIS_PERF_SMALL_FILES:-1000}"
small_bytes="${IRIS_PERF_SMALL_BYTES:-16384}"
work_root="${IRIS_PERF_WORK_ROOT:-}"
keep="${IRIS_PERF_KEEP_CONTAINERS:-0}"
sftp_image="${IRIS_PERF_SFTP_IMAGE:-atmoz/sftp:alpine}"
sftp_port="${IRIS_PERF_SFTP_PORT:-2222}"
sftp_security_smoke="${IRIS_PERF_SFTP_SECURITY_SMOKE:-0}"
ready_timeout="${IRIS_PERF_READY_TIMEOUT_SECONDS:-60}"
ssh_keyscan_timeout="${IRIS_PERF_SSH_KEYSCAN_TIMEOUT_SECONDS:-5}"
smb_image="${IRIS_PERF_SAMBA_IMAGE:-}"
owned_smb_image=""
native_smb_dir=""
native_smb_pid=""
use_native_smb=0
smb_user=iris
smb_port="${IRIS_PERF_SMB_PORT:-1445}"
smb_mount="${IRIS_PERF_SMB_MOUNT:-}"
cifs_stages="${IRIS_PERF_CIFS_STAGES:-0}"
app_benchmark="${IRIS_PERF_APP_BENCHMARK:-0}"
cifs_stage_mount=""
smb_paging_files="${IRIS_PERF_SMB_PAGING_FILES:-0}"
skip_smb="${IRIS_PERF_SKIP_SMB:-0}"
skip_sftp="${IRIS_PERF_SKIP_SFTP:-0}"
smb_min_protocol="${IRIS_PERF_SMB_MIN_PROTOCOL:-}"
smb_max_protocol="${IRIS_PERF_SMB_MAX_PROTOCOL:-}"
smb_server_signing="${IRIS_PERF_SMB_SERVER_SIGNING:-}"
smb_encryption="${IRIS_PERF_SMB_ENCRYPTION:-}"
smb_log_level="${IRIS_PERF_SMB_LOG_LEVEL:-2}"
smb_auth_audit_level="${IRIS_PERF_SMB_AUTH_AUDIT_LEVEL:-}"
smb2_credits_level="${IRIS_PERF_SMB2_CREDITS_LEVEL:-}"
smb_log_config="$smb_log_level"
if [[ -n "$smb_auth_audit_level" ]]; then
  smb_log_config+=" auth_audit:$smb_auth_audit_level"
fi
if [[ -n "$smb2_credits_level" ]]; then
  smb_log_config+=" smb2_credits:$smb2_credits_level"
fi

usage() {
  cat <<'USAGE'
Usage: scripts/perf-transfer-containers.sh

Runs the v0.5 P0 transfer benchmark harness against local test servers.
The script prints measurements to stdout and keeps all generated payloads under
a temporary directory unless IRIS_PERF_WORK_ROOT is set.
SFTP readiness requires Python 3 (standard library only) for a monotonic deadline.

Environment:
  IRIS_PERF_BYTES            Large-file size in bytes (default: 67108864).
  IRIS_PERF_SMALL_FILES      Number of small files (default: 1000).
  IRIS_PERF_SMALL_BYTES      Small-file size in bytes (default: 16384).
  IRIS_PERF_SFTP_IMAGE       SFTP container image (default: atmoz/sftp:alpine).
  IRIS_PERF_SFTP_PORT        Loopback SFTP port (default: 2222).
  IRIS_PERF_SFTP_SECURITY_SMOKE=1 test group14 rekeys and DH groups 16/18.
  IRIS_PERF_READY_TIMEOUT_SECONDS Readiness deadline (default: 60).
  IRIS_PERF_SSH_KEYSCAN_TIMEOUT_SECONDS Per-scan timeout (default: 5).
  IRIS_PERF_SAMBA_IMAGE      Local Samba sha256 image ID (never a registry tag).
                             If unset on macOS, use Homebrew Samba >= 4.25.1:
                             brew install samba (brew upgrade samba if older).
                             Uses samba-dot-org-smbd, current Unix user, private
                             per-run state, no sudo; native server stops on exit.
                             Uses /tmp by default to keep Unix socket paths short;
                             choose a short IRIS_PERF_WORK_ROOT if overriding.
                             Else build a signed Debian snapshot test rootfs
                             (requires Linux, sudo, debootstrap, archive keyring).
  IRIS_PERF_DEBIAN_KEYRING   Host archive keyring for that build (default:
                             /usr/share/keyrings/debian-archive-keyring.gpg).
  IRIS_PERF_SMB_PORT         Loopback SMB port (default: 1445).
  IRIS_PERF_CIFS_STAGES=1    Also test SFTP over a Linux SMB3 mount (both Docker servers,
                             cifs-utils, coreutils timeout and noninteractive sudo required).
                             With IRIS_PERF_APP_COPY=1, run the application mapped-SMB
                             functional test. IRIS_PERF_APP_BENCHMARK=1 runs a separate
                             report-only equal-result move benchmark.
  IRIS_PERF_SMB_MOUNT        Existing SMB mount path to benchmark. If unset,
                             macOS is auto-mounted; Linux prints mount guidance.
  IRIS_PERF_SFTP_BASELINE    Compare to a trusted dev sftp_perf_transfer binary.
  IRIS_PERF_APP_COPY=1       Run the Linux application mapped-SMB functional test.
  IRIS_PERF_APP_BENCHMARK=1  Compare application MoveUpload/MoveDownload through mapped
                             SFTP and the SMB mount; report timings without a speed gate.
                             Requires IRIS_PERF_CIFS_STAGES=1 and is separate from functional CI.
  IRIS_PERF_SKIP_SMB=1       Run only SFTP benchmarks.
  IRIS_PERF_SKIP_SFTP=1      Run only SMB integration/benchmarks.
  IRIS_PERF_SMB_MIN_PROTOCOL Samba server minimum protocol (for example SMB2_10).
  IRIS_PERF_SMB_MAX_PROTOCOL Samba server maximum protocol (for example SMB3_00).
  IRIS_PERF_SMB_SERVER_SIGNING Samba server signing policy (for example mandatory).
  IRIS_PERF_SMB_ENCRYPTION   Samba encryption policy (off or required).
                             Native macOS requires mandatory signing/encryption;
                             protocol overrides must stay within SMB2_10..SMB3_11.
                             Its SMB port must be unprivileged (1024-65535).
  IRIS_PERF_SMB_LOG_LEVEL    Samba base log level (default: 2; integer 0-10).
  IRIS_PERF_SMB_AUTH_AUDIT_LEVEL
                             Optional auth_audit class level (0-10; unset by default).
  IRIS_PERF_SMB2_CREDITS_LEVEL
                             Optional smb2_credits class level (0-10; unset by default).
  IRIS_PERF_KEEP_CONTAINERS=1 Keep containers and generated payloads.
USAGE
}

if [[ "${1:-}" == "-h" || "${1:-}" == "--help" ]]; then
  usage
  exit 0
fi

require_cmd() {
  command -v "$1" >/dev/null 2>&1 || {
    echo "required command is missing: $1" >&2
    exit 1
  }
}

validate_timeout() {
  local name="$1"
  local value="$2"
  if [[ ! "$value" =~ ^[1-9][0-9]{0,17}$ ]]; then
    echo "$name must be a positive integer" >&2
    exit 2
  fi
}

wait_for_port() {
  local host="$1"
  local port="$2"
  local label="$3"
  local deadline=$((SECONDS + ready_timeout))
  while (( SECONDS < deadline )); do
    if nc -z "$host" "$port" >/dev/null 2>&1; then
      return 0
    fi
    sleep 1
  done
  echo "$label did not become reachable at $host:$port" >&2
  return 1
}

make_payloads() {
  mkdir -p "$payload_root/small-files"
  # POSIX sparse allocation also works on macOS, which has no truncate tool.
  dd if=/dev/zero of="$payload_root/large.bin" bs=1 count=0 seek="$bytes" 2>/dev/null
  local index
  for index in $(seq 1 "$small_files"); do
    dd if=/dev/zero of="$payload_root/small-files/file-$(printf '%04d' "$index").bin" bs=1 count=0 seek="$small_bytes" 2>/dev/null
  done
}

start_sftp() {
  mkdir "$stage_root"
  local fixture_uid
  fixture_uid=$(id -u)
  if [[ "$fixture_uid" == 0 ]]; then fixture_uid=1000; fi
  docker rm -f "$sftp_container" >/dev/null 2>&1 || true
  docker run -d \
    --name "$sftp_container" \
    -p "127.0.0.1:$sftp_port:22" \
    -v "$stage_root:/home/iris/stages" \
    "$sftp_image" \
    "iris:iris:${fixture_uid}:1000:upload" >/dev/null
  wait_for_port 127.0.0.1 "$sftp_port" "SFTP container"
}

prepare_sftp_security_smoke() {
  local kex="$1"
  local home_dir="$work_root/home"
  local known_hosts="$home_dir/.ssh/known_hosts"
  case "$kex" in
    diffie-hellman-group14-sha256|diffie-hellman-group16-sha512|diffie-hellman-group18-sha512) ;;
    *) echo "unsupported SFTP KEX smoke algorithm" >&2; return 2 ;;
  esac
  mkdir -p "$home_dir/.ssh"
  chmod 700 "$home_dir/.ssh"

  # The published port can be open before the image finishes generating keys.
  # Wait for a parseable host key before validating the forced sshd config.
  if ! docker exec -i "$sftp_container" /bin/sh -s -- "$ready_timeout" <<'SH'
set -eu
timeout="$1"
attempt=0
while [ "$attempt" -lt "$timeout" ]; do
  if [ -s /etc/ssh/ssh_host_ed25519_key ] &&
      ssh-keygen -y -f /etc/ssh/ssh_host_ed25519_key >/dev/null 2>&1; then
    exit 0
  fi
  attempt=$((attempt + 1))
  sleep 1
done
echo "SFTP test server host key did not become ready" >&2
exit 1
SH
  then
    echo "SFTP test server did not finish generating its host key" >&2
    return 1
  fi
  # Keep one pristine image config so each forced algorithm replaces, rather
  # than stacks on, the previous KEX directive.
  if ! docker exec -i "$sftp_container" /bin/sh -s -- "$kex" <<'SH'
set -eu
kex="$1"
config=/etc/ssh/sshd_config
base="${config}.iris-base"
temporary="${config}.iris-security-smoke"
if [ ! -f "$base" ]; then
  cp "$config" "$base"
fi
{
  printf 'KexAlgorithms %s\n' "$kex"
  printf '%s\n' 'RekeyLimit 128K'
  cat "$base"
} > "$temporary"
chmod 644 "$temporary"
mv "$temporary" "$config"
/usr/sbin/sshd -t -f "$config"
SH
  then
    echo "Could not configure the SFTP test server's forced KEX" >&2
    return 1
  fi
  docker restart "$sftp_container" >/dev/null || {
    echo "Could not restart the SFTP test server with the security smoke settings" >&2
    return 1
  }
  wait_for_port 127.0.0.1 "$sftp_port" "SFTP security smoke container"

  # Pin the configured host key directly because ssh-keyscan may not negotiate
  # these forced KEX groups. Some atmoz images have no .pub sidecar.
  local effective_config host_key key_type key_data effective_kex effective_rekey
  effective_config="$(docker exec "$sftp_container" /usr/sbin/sshd -T -f /etc/ssh/sshd_config)" || {
    echo "Could not inspect the SFTP test server's effective sshd configuration" >&2
    return 1
  }
  effective_kex="$(grep -i '^kexalgorithms ' <<<"$effective_config" | tr '[:upper:]' '[:lower:]' || true)"
  if [[ "$effective_kex" != "kexalgorithms $kex" ]]; then
    echo "SFTP test server effective KEX was '${effective_kex:-<missing>}', expected '$kex'" >&2
    return 1
  fi
  effective_rekey="$(grep -i '^rekeylimit ' <<<"$effective_config" | tr '[:upper:]' '[:lower:]' || true)"
  if [[ "$effective_rekey" != 'rekeylimit 131072 0' ]]; then
    echo "SFTP test server effective rekey limit was '${effective_rekey:-<missing>}', expected 128 KiB" >&2
    return 1
  fi
  printf 'SFTP security smoke: %s; %s\n' "$effective_kex" "$effective_rekey" >&2
  host_key="$(docker exec "$sftp_container" ssh-keygen -y -f /etc/ssh/ssh_host_ed25519_key)" || {
    echo "Could not derive the SFTP test server's public host key" >&2
    return 1
  }
  read -r key_type key_data _ <<<"$host_key"
  if [[ -z "$key_type" || -z "$key_data" ]]; then
    echo "SFTP test server returned an invalid public host key" >&2
    return 1
  fi
  printf '[127.0.0.1]:%s %s %s\n' "$sftp_port" "$key_type" "$key_data" > "$known_hosts"
  chmod 600 "$known_hosts"
  export HOME="$home_dir"
}

prepare_known_hosts() {
  local home_dir="$work_root/home"
  local known_hosts="$home_dir/.ssh/known_hosts"
  local scan_output="$work_root/ssh-keyscan.out"
  local scan_error="$work_root/ssh-keyscan.err"
  if [[ "$sftp_security_smoke" == "1" ]]; then
    prepare_sftp_security_smoke diffie-hellman-group14-sha256
    return
  fi
  mkdir -p "$home_dir/.ssh"
  chmod 700 "$home_dir/.ssh"
  if python3 - "$ready_timeout" "$ssh_keyscan_timeout" "$sftp_port" "$scan_output" "$scan_error" <<'PY'
import os
import subprocess
import sys
import time

budget, ceiling, port, output, error = sys.argv[1:]
deadline = time.monotonic() + int(budget)
ceiling_seconds = int(ceiling)
while True:
    with open(output, "wb") as stdout, open(error, "wb") as stderr:
        # Start the timer after local file setup so its timeout is not stale.
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            break
        # ssh-keyscan accepts only whole seconds: keep the integer argument
        # at least 1 but never above the configured ceiling, and enforce the
        # exact fractional remainder via the subprocess timeout so slow scans
        # still stop at the monotonic deadline.
        scan_timeout = min(ceiling_seconds, max(1, int(remaining)))
        try:
            result = subprocess.run(
                ["ssh-keyscan", "-T", str(scan_timeout), "-p", port, "127.0.0.1"],
                stdout=stdout, stderr=stderr, timeout=remaining, check=False,
            )
        except subprocess.TimeoutExpired:
            break
    if result.returncode == 0 and os.path.getsize(output):
        sys.exit(0)
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        break
    time.sleep(min(1, remaining))
sys.exit(1)
PY
  then
    mv "$scan_output" "$known_hosts"
    chmod 600 "$known_hosts"
    export HOME="$home_dir"
    return 0
  fi
  echo "SFTP server did not provide an SSH host key within ${ready_timeout}s" >&2
  if [[ -s "$scan_error" ]]; then
    tail -c 2048 "$scan_error" >&2
  fi
  return 1
}

roundtrip_sftp_fixture() {
  local source="$1" output="$2"
  (
    cd "$repo_root"
    IRIS_FIXTURE_USER=iris IRIS_FIXTURE_PASSWORD=iris \
      cargo run -p iris-remote-transport --release --example sftp_perf_transfer -- \
        "$sftp_port" "$source" "${3:-$stage_root}" "$output"
  )
}

run_application_transfer_test() {
  local test_name="$1" fixture_mount="$2" log="$3"
  (
    cd "$repo_root"
    export IRIS_FIXTURE_USER=iris IRIS_FIXTURE_PASSWORD=iris
    export IRIS_FIXTURE_PORT="$sftp_port" IRIS_FIXTURE_MOUNT="$fixture_mount"
    export IRIS_PERF_BYTES="$bytes"
    export XDG_DATA_HOME="$HOME/.local/share" XDG_CONFIG_HOME="$HOME/.config"
    mkdir -p "$XDG_DATA_HOME"
    cargo test --locked -p iris-ui-shell --lib "$test_name" -- --ignored --nocapture | tee "$log"
    grep -q '1 passed' "$log"
  )
}

run_sftp_benchmarks() {
  prepare_known_hosts
  if [[ "${IRIS_PERF_APP_COPY:-0}" == 1 ]]; then
    run_application_transfer_test mapped_ssh_container "$stage_root" "$work_root/app-copy.log"
    return
  fi
  if [[ -n "${IRIS_PERF_SFTP_BASELINE:-}" ]]; then
    (
      cd "$repo_root"
      cargo build --locked -p iris-remote-transport --release --example sftp_perf_transfer
      IRIS_FIXTURE_USER=iris IRIS_FIXTURE_PASSWORD=iris \
        python3 scripts/compare-sftp.py "$work_root" "$sftp_port" \
          "${CARGO_TARGET_DIR:-target}/release/examples/sftp_perf_transfer" "$IRIS_PERF_SFTP_BASELINE" \
          "$bytes" "$small_files" "$small_bytes"
    )
    return
  fi
  mkdir -p "$work_root/sftp-download"
  for name in large.bin small-files; do
    roundtrip_sftp_fixture "$payload_root/$name" "$work_root/sftp-download/$name"
  done
  cmp "$payload_root/large.bin" "$work_root/sftp-download/large.bin"
  diff -r "$payload_root/small-files" "$work_root/sftp-download/small-files"
  if [[ "$sftp_security_smoke" == "1" ]]; then
    run_sftp_kex_fallback_smokes
  fi
}

run_sftp_kex_fallback_smokes() {
  local group kex download_path
  local smoke_payload="$payload_root/sftp-kex-smoke.txt"
  mkdir -p "$work_root/sftp-kex-download"
  printf 'Iris SFTP KEX fallback smoke\n' > "$smoke_payload"

  for group in 16 18; do
    kex="diffie-hellman-group${group}-sha512"
    download_path="$work_root/sftp-kex-download/group${group}.txt"
    prepare_sftp_security_smoke "$kex"
    roundtrip_sftp_fixture "$smoke_payload" "$download_path"
    cmp "$smoke_payload" "$download_path"
  done
}

start_native_samba() {
  require_cmd brew
  local prefix smbd version uid
  prefix="$(brew --prefix samba)"
  smbd="$prefix/sbin/samba-dot-org-smbd"
  require_cmd "$smbd"
  require_cmd "$prefix/bin/testparm"
  version="$("$smbd" --version)"
  # Match the patched upstream baseline used by the Linux test-server builder.
  if [[ ! "$version" =~ ^Version\ ([0-9]+)\.([0-9]+)\.([0-9]+)($|[-+]) ]] ||
      ! (( 10#${BASH_REMATCH[1]} > 4 ||
          (10#${BASH_REMATCH[1]} == 4 && 10#${BASH_REMATCH[2]} > 25) ||
          (10#${BASH_REMATCH[1]} == 4 && 10#${BASH_REMATCH[2]} == 25 && 10#${BASH_REMATCH[3]} >= 1) )); then
    echo "Homebrew Samba >= 4.25.1 required; run brew upgrade samba" >&2
    return 2
  fi
  uid="$(id -u)"
  smb_user="$(id -un)"
  if [[ "$uid" == 0 || ! "$smb_user" =~ ^[a-zA-Z0-9_.-]+$ ]]; then
    echo "native Samba requires an unprivileged Unix account with a simple short name" >&2
    return 2
  fi
  if (( smb_port < 1024 )); then
    echo "native Samba requires an SMB port in 1024-65535" >&2
    return 2
  fi
  case "${smb_min_protocol:-SMB2_10}:${smb_max_protocol:-SMB3_11}" in
    SMB2_10:SMB2_10|SMB2_10:SMB3_00|SMB2_10:SMB3_02|SMB2_10:SMB3_11|SMB3_00:SMB3_00|SMB3_00:SMB3_02|SMB3_00:SMB3_11|SMB3_02:SMB3_02|SMB3_02:SMB3_11|SMB3_11:SMB3_11) ;;
    *) echo "native Samba protocols must stay within SMB2_10..SMB3_11 in order" >&2; return 2 ;;
  esac
  if [[ "${smb_server_signing:-mandatory}" != mandatory || "${smb_encryption:-required}" != required ]]; then
    echo "native Samba requires mandatory signing and required encryption" >&2
    return 2
  fi
  # smb.conf expands percent substitutions; never interpret paths or log levels
  # as extra config lines. All other interpolated values are validated above.
  case "$work_root" in
    *$'\n'*|*$'\r'*|*%*) echo "unsupported native Samba config path" >&2; return 2 ;;
  esac
  native_smb_dir="$(mktemp -d "$work_root/samba-native.XXXXXX")"
  chmod 700 "$native_smb_dir"
  mkdir -m 700 "$native_smb_dir"/{private,state,cache,lock,pid,logs,ncalrpc,winbind}
  cat >"$native_smb_dir/smb.conf" <<EOF
[global]
workgroup = WORKGROUP
server role = standalone server
security = user
map to guest = Never
disable netbios = yes
interfaces = 127.0.0.1
bind interfaces only = yes
smb ports = $smb_port
server min protocol = ${smb_min_protocol:-SMB2_10}
server max protocol = ${smb_max_protocol:-SMB3_11}
server signing = mandatory
smb encrypt = required
private dir = $native_smb_dir/private
state directory = $native_smb_dir/state
cache directory = $native_smb_dir/cache
lock directory = $native_smb_dir/lock
pid directory = $native_smb_dir/pid
ncalrpc dir = $native_smb_dir/ncalrpc
winbindd socket directory = $native_smb_dir/winbind
passdb backend = smbpasswd:$native_smb_dir/private/smbpasswd
log file = $native_smb_dir/logs/log.%m
log level = $smb_log_config
load printers = no
printcap name = /dev/null
disable spoolss = yes
[bench]
path = $work_root/samba-share
read only = no
guest ok = no
valid users = $smb_user
EOF
  # Private smbpasswd-format entry for the synthetic password "iris" (NT hash
  # MD4(UTF-16LE("iris"))). Writing this per-run file avoids smbpasswd -a's root
  # requirement and never modifies the user's system account or Samba database.
  (umask 077; printf '%s:%s:XXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXX:A224A29E508493ECD70572422203EC18:[U          ]:LCT-%08X:\n' \
    "$smb_user" "$uid" "$(date +%s)" >"$native_smb_dir/private/smbpasswd")
  "$prefix/bin/testparm" -s "$native_smb_dir/smb.conf" >"$native_smb_dir/logs/testparm.log" 2>&1
  "$smbd" --foreground --no-process-group --configfile="$native_smb_dir/smb.conf" \
    >"$native_smb_dir/logs/daemon.log" 2>&1 &
  native_smb_pid=$!
  wait_for_port 127.0.0.1 "$smb_port" "Native Samba"
  kill -0 "$native_smb_pid"
}

start_samba() {
  mkdir -p "$work_root/samba-share"
  if (( smb_paging_files > 0 )); then
    local suffix
    suffix="$(printf 'x%.0s' {1..180})"
    for ((index = 0; index < smb_paging_files; index++)); do
      : >"$work_root/samba-share/paging-$(printf '%06d' "$index")-$suffix"
    done
  fi
  if [[ "$use_native_smb" == 1 ]]; then
    start_native_samba
    return
  fi
  if [[ -z "$smb_image" ]]; then
    smb_image="$(bash "$script_dir/build-test-samba.sh")"
    owned_smb_image="$smb_image"
  fi
  if [[ ! "$smb_image" =~ ^sha256:[0-9a-f]{64}$ ]]; then
    echo "IRIS_PERF_SAMBA_IMAGE must be a local sha256 image ID" >&2
    return 2
  fi
  docker rm -f "$smb_container" >/dev/null 2>&1 || true
  local samba_args=(
    run -d --pull=never
    --name "$smb_container"
    -p "127.0.0.1:$smb_port:445"
    -v "$work_root/samba-share:/mount"
    "$smb_image"
  )
  if [[ -n "$smb_min_protocol" ]]; then
    samba_args+=(-g "server min protocol = $smb_min_protocol")
  fi
  if [[ -n "$smb_max_protocol" ]]; then
    samba_args+=(-g "server max protocol = $smb_max_protocol")
  fi
  if [[ -n "$smb_server_signing" ]]; then
    samba_args+=(-g "server signing = $smb_server_signing")
  fi
  if [[ -n "$smb_encryption" ]]; then
    samba_args+=(-g "smb encrypt = $smb_encryption")
  fi
  samba_args+=(-g "workgroup = WORKGROUP")
  samba_args+=(-g "log level = $smb_log_config")
  docker "${samba_args[@]}" >/dev/null
  wait_for_port 127.0.0.1 "$smb_port" "Samba container"
}

mount_smb_if_possible() {
  if [[ -n "$smb_mount" ]]; then
    smb_mount_result="$smb_mount"
    return 0
  fi

  local mount_dir="$work_root/smb-mount"
  mkdir -p "$mount_dir"
  case "$(uname -s)" in
    Darwin)
      # Only synthetic benchmark credentials; don't echo mount errors/URLs.
      if ! mount_smbfs "//$smb_user:iris@127.0.0.1:$smb_port/bench" "$mount_dir" >"$work_root/smb-mount.log" 2>&1; then
        echo "SMB mount failed; native smoke completed, skipping mounted measurements" >&2
        return 1
      fi
      mounted_by_script="$mount_dir"
      smb_mount_result="$mount_dir"
      ;;
    Linux)
      cat >&2 <<EOF
SMB container is running, but Linux CIFS mounting usually requires elevated
privileges. Mount it separately, then rerun with:

  sudo mount -t cifs //127.0.0.1/bench "$mount_dir" -o port=$smb_port,username=iris,password=iris,vers=3.0,noserverino
  IRIS_PERF_SMB_MOUNT="$mount_dir" scripts/perf-transfer-containers.sh

Skipping SMB measurements in this run.
EOF
      return 1
      ;;
    *)
      echo "automatic SMB mount is unsupported on this platform; set IRIS_PERF_SMB_MOUNT" >&2
      return 1
      ;;
  esac
}

# Keep the mount outside the recursively cleaned fixture tree, even on error.
# Call from a subshell so the per-mount EXIT trap cannot replace main cleanup.
mount_cifs_stage() {
  cifs_stage_mount=$(mktemp -d /tmp/iris-cifs.XXXXXXXX)
  trap 'if mountpoint -q "$cifs_stage_mount"; then sudo -n umount "$cifs_stage_mount" || exit 1; fi; rmdir "$cifs_stage_mount"' EXIT
  # A listening TCP port can precede smbd's session handler. Let the real
  # mount handshake establish readiness, but bound each attempt and the retries.
  local attempt mount_error
  for attempt in 1 2 3 4 5; do
    if mount_error=$(timeout 5s sudo -n mount -t cifs //127.0.0.1/bench "$cifs_stage_mount" \
      -o "port=$smb_port,username=$smb_user,password=iris,vers=3.1.1,seal,uid=$(id -u),dir_mode=0700,file_mode=0600,actimeo=0,cache=none,nolease,nosuid,nodev,noexec" 2>&1); then
      return 0
    fi
    if mountpoint -q "$cifs_stage_mount"; then return 0; fi
    if [[ "$attempt" == 5 ]]; then
      printf '%s\n' "$mount_error" >&2
      echo "SMB mount did not become ready after $attempt attempts" >&2
      return 1
    fi
    sleep 1
  done
}

# Run the same SSH client against a second view of the stage directory.
roundtrip_cifs_stages() (
  mount_cifs_stage
  local source="$payload_root/cifs.bin" output="$work_root/sftp-download/cifs.bin"
  head -c 1048576 /dev/urandom >"$source"
  roundtrip_sftp_fixture "$source" "$output" "$cifs_stage_mount/stages"
  cmp "$source" "$cifs_stage_mount/stages/cifs.bin"
  cmp "$source" "$output"
  cmp "$source" "$work_root/sftp-download/cifs.moved"
)

run_cifs_application_test() (
  local test_name="${1:-mapped_smb_container}" log="${2:-$work_root/app-smb.log}"
  mount_cifs_stage
  run_application_transfer_test "$test_name" "$cifs_stage_mount/stages" "$log"
)

run_smb_benchmarks() {
  start_samba
  if [[ "$cifs_stages" == 1 && "$app_benchmark" == 1 ]]; then
    run_cifs_application_test mapped_smb_application_benchmark "$work_root/app-smb-benchmark.log"
    return
  fi
  if [[ "$cifs_stages" == 1 && "${IRIS_PERF_APP_COPY:-0}" == 1 ]]; then
    run_cifs_application_test
    return
  fi
  (
    cd "$repo_root"
    IRIS_SMB_HOST=127.0.0.1 \
      IRIS_SMB_PORT="$smb_port" \
      IRIS_SMB_SHARE=bench \
      IRIS_SMB_USER="$smb_user" \
      IRIS_SMB_PASSWORD=iris \
      IRIS_SMB_SMOKE_PAYLOAD="$payload_root/smb-smoke.bin" \
      IRIS_SMB_SMOKE_BYTES="$bytes" \
      IRIS_SMB_PAGING_FILES="$smb_paging_files" \
      cargo run -p iris-backends --release --example smb_native_smoke
  )
  if [[ "$cifs_stages" == 1 ]]; then
    roundtrip_cifs_stages
    return
  fi
  local mount_dir
  if ! mount_smb_if_possible; then
    return 0
  fi
  mount_dir="$smb_mount_result"

  cp "$payload_root/large.bin" "$mount_dir/large.bin"
  rm -rf "$mount_dir/small-files"
  cp -R "$payload_root/small-files" "$mount_dir/small-files"

  (
    cd "$repo_root"
    cargo run -p iris-transfer --release --example backend_copy_perf -- \
      --src-kind smb --src-root "$mount_dir" --src-path large.bin \
      --dst-kind local --dst-root "$work_root/smb-download" --dst-path large.bin \
      --mode file
    cargo run -p iris-transfer --release --example backend_copy_perf -- \
      --src-kind local --src-root "$payload_root" --src-path large.bin \
      --dst-kind smb --dst-root "$mount_dir" --dst-path upload-large.bin \
      --mode file
    cargo run -p iris-transfer --release --example backend_copy_perf -- \
      --src-kind smb --src-root "$mount_dir" --src-path small-files \
      --dst-kind local --dst-root "$work_root/smb-download" --dst-path small-files \
      --mode directory
    cargo run -p iris-transfer --release --example backend_copy_perf -- \
      --src-kind local --src-root "$payload_root" --src-path small-files \
      --dst-kind smb --dst-root "$mount_dir" --dst-path upload-small-files \
      --mode directory
  )
}

report_samba_setting() {
  local section="$1"
  local parameter="$2"
  local value
  if value=$(docker exec "$smb_container" testparm -s \
      --section-name="$section" --parameter-name="$parameter" 2>/dev/null \
      | tail -c 512 | tail -n 1 | sed 's/iris/[redacted]/g' | tail -c 512); then
    [[ -n "$value" ]] || value="<empty>"
  else
    value="<unavailable>"
  fi
  printf '  [%s] %s=%s\n' "$section" "$parameter" "$value" >&2
}

report_container() {
  local name="$1"
  if ! docker container inspect "$name" >/dev/null 2>&1; then
    return 0
  fi
  docker inspect --format 'container={{.Name}} state={{.State.Status}} exit_code={{.State.ExitCode}} error={{.State.Error}}' "$name" 2>&1 \
    | tail -c 2048 | sed 's/iris/[redacted]/g' | tail -c 2048 >&2 || true
  docker logs --tail 100 "$name" 2>&1 \
    | tail -c 8192 | sed 's/iris/[redacted]/g' | tail -c 8192 >&2 || true
  if [[ "$name" == "$smb_container" ]]; then
    echo "Samba effective configuration (allowlisted settings):" >&2
    report_samba_setting global 'log level'
    report_samba_setting global 'log file'
    report_samba_setting global 'server min protocol'
    report_samba_setting global 'server max protocol'
    report_samba_setting global 'server signing'
    report_samba_setting global 'smb encrypt'
    report_samba_setting global 'map to guest'
    report_samba_setting bench 'guest ok'
    echo "Samba runtime debug levels:" >&2
    docker exec "$name" smbcontrol smbd debuglevel 2>&1 \
      | tail -c 2048 | sed 's/iris/[redacted]/g' | tail -c 2048 >&2 || true
    echo "Samba log files (last 4096 bytes each; combined output capped at 8192 bytes):" >&2
    docker exec "$name" sh -c 'found=0; count=0; for file in /var/log/samba/log.smbd /var/log/samba/log.*; do
      [ -f "$file" ] || continue
      # The explicit primary log may also appear in the glob; report it only once.
      if [ "$file" = /var/log/samba/log.smbd ] && [ "$found" -eq 1 ]; then continue; fi
      [ "$count" -lt 2 ] || break
      found=1
      count=$((count + 1))
      printf "\n--- %s ---\n" "$file"
      tail -c 4096 "$file"
    done
    [ "$found" -eq 1 ] || echo "no matching /var/log/samba/log.* files found"
    printf "\nSMB2 QueryDirectory diagnostics (numeric fields only):\n"
    count=0
    for file in /var/log/samba/log.smbd /var/log/samba/log.*; do
      [ -f "$file" ] || continue
      if [ "$file" = /var/log/samba/log.smbd ] && [ "$count" -gt 0 ]; then continue; fi
      [ "$count" -lt 2 ] || break
      count=$((count + 1))
      # Filter a bounded log window before tailing selected output: debuglevel
      # 10 can push request-verification lines out of a short raw tail.
      tail -c 65536 "$file" | sed -nE \
        -e "s/.*mid [0-9]+, CreditCharge: ([0-9]+), NeededCharge: ([0-9]+).*/credit_check: charge=\\1 needed=\\2/p" \
        -e "s/.*CreditCharge too low, given ([0-9]+), needed ([0-9]+).*/credit_rejected: given=\\1 needed=\\2/p" \
        -e "s/.*smbd_smb2_request_find_done: in_output_buffer_length = ([0-9]+).*/query_output_limit=\\1/p" \
        -e "s/.*smbd_smb2_request_find_done: out_output_buffer.length = ([0-9]+).*/query_response_bytes=\\1/p" \
        | tail -n 64
    done' \
      2>&1 | tail -c 8192 | sed 's/iris/[redacted]/g' | tail -c 8192 >&2 || true
  fi
}

cleanup() {
  local status=$?
  if (( status != 0 )); then
    echo "Container diagnostics after transfer smoke failure:" >&2
    if [[ "$skip_sftp" != 1 ]]; then report_container "$sftp_container"; fi
    if [[ "$skip_smb" != 1 ]]; then
      if [[ "$use_native_smb" == 1 ]]; then
        echo "Native Samba daemon diagnostics (last 4096 bytes):" >&2
        if [[ -n "$native_smb_dir" ]]; then
          tail -c 4096 "$native_smb_dir/logs/daemon.log" 2>/dev/null | sed 's/iris/[redacted]/g' | tail -c 4096 >&2 || true
        fi
      else
        report_container "$smb_container"
      fi
    fi
  fi
  if [[ -n "${mounted_by_script:-}" && ( "$keep" != 1 || "$use_native_smb" == 1 ) ]]; then
    umount "$mounted_by_script" >/dev/null 2>&1 || true
  fi
  # Native servers are never left running after the harness exits, even when
  # payload/state retention is requested. Stop before removing their private DB.
  if [[ -n "$native_smb_pid" ]]; then
    kill "$native_smb_pid" 2>/dev/null || true
    wait "$native_smb_pid" 2>/dev/null || true
  fi
  if [[ "$keep" != "1" ]]; then
    if [[ "$skip_sftp" != 1 ]]; then docker rm -f "$sftp_container" >/dev/null 2>&1 || true; fi
    if [[ -z "$native_smb_dir" && "$skip_smb" != 1 && -n "$smb_image" ]]; then
      docker rm -f "$smb_container" >/dev/null 2>&1 || true
    fi
    if [[ -n "$native_smb_dir" ]]; then rm -rf "$native_smb_dir"; fi
    if [[ -n "$owned_smb_image" ]]; then
      docker image rm "$owned_smb_image" >/dev/null 2>&1 || true
    fi
    if [[ -n "${created_work_root:-}" ]]; then
      rm -rf "$created_work_root"
    fi
  else
    echo "kept perf work root: $work_root" >&2
  fi
  exit "$status"
}

validate_port() {
  if [[ ! "$2" =~ ^[1-9][0-9]{0,4}$ ]] || (( $2 > 65535 )); then
    echo "$1 must be a port number in 1-65535" >&2
    exit 2
  fi
}

if [[ "$skip_smb" != 1 ]]; then validate_port IRIS_PERF_SMB_PORT "$smb_port"; fi
if [[ "$skip_sftp" != 1 ]]; then validate_port IRIS_PERF_SFTP_PORT "$sftp_port"; fi
validate_timeout IRIS_PERF_READY_TIMEOUT_SECONDS "$ready_timeout"
validate_timeout IRIS_PERF_SSH_KEYSCAN_TIMEOUT_SECONDS "$ssh_keyscan_timeout"
if [[ "$app_benchmark" != "0" && "$app_benchmark" != "1" ]]; then
  echo "IRIS_PERF_APP_BENCHMARK must be 0 or 1" >&2
  exit 2
fi
if [[ "$app_benchmark" == "1" && ( "$cifs_stages" != "1" || "${IRIS_PERF_APP_COPY:-0}" == "1" ) ]]; then
  echo "IRIS_PERF_APP_BENCHMARK requires CIFS stages and cannot run with IRIS_PERF_APP_COPY" >&2
  exit 2
fi
if [[ "$sftp_security_smoke" != "0" && "$sftp_security_smoke" != "1" ]]; then
  echo "IRIS_PERF_SFTP_SECURITY_SMOKE must be 0 or 1" >&2
  exit 2
fi
if [[ "$skip_smb" != "1" && ! "$smb_log_level" =~ ^(10|[0-9])$ ]]; then
  echo "IRIS_PERF_SMB_LOG_LEVEL must be an integer from 0 to 10" >&2
  exit 2
fi
if [[ "$skip_smb" != "1" && -n "$smb_auth_audit_level" && ! "$smb_auth_audit_level" =~ ^(10|[0-9])$ ]]; then
  echo "IRIS_PERF_SMB_AUTH_AUDIT_LEVEL must be an integer from 0 to 10" >&2
  exit 2
fi
if [[ "$skip_smb" != "1" && -n "$smb2_credits_level" && ! "$smb2_credits_level" =~ ^(10|[0-9])$ ]]; then
  echo "IRIS_PERF_SMB2_CREDITS_LEVEL must be an integer from 0 to 10" >&2
  exit 2
fi

if [[ "$skip_smb" != 1 && "$(uname -s)" == Darwin && -z "$smb_image" ]]; then
  use_native_smb=1
fi
if [[ "$skip_sftp" != 1 || ( "$skip_smb" != 1 && "$use_native_smb" != 1 ) ]]; then
  require_cmd docker
fi
require_cmd nc
require_cmd cargo
if [[ "$skip_sftp" != "1" ]]; then
  require_cmd ssh-keyscan
  require_cmd python3
fi

if [[ "$cifs_stages" == 1 ]]; then
  if [[ "$(uname -s)" != Linux || "$skip_sftp" != 0 || "$skip_smb" != 0 || -n "$work_root$smb_mount${IRIS_PERF_SFTP_BASELINE:-}" ]]; then
    echo "CIFS stage testing requires both Linux containers and a fresh work root" >&2
    exit 2
  fi
  require_cmd mountpoint
  require_cmd mount.cifs
  require_cmd timeout
fi

if [[ -z "$work_root" ]]; then
  # macOS TMPDIR is often too long for Samba's Unix-domain socket paths.
  temp_root="${TMPDIR:-/tmp}"
  if [[ "$use_native_smb" == 1 ]]; then temp_root=/tmp; fi
  work_root="$(mktemp -d "$temp_root/iris-perf-transfer.XXXXXX")"
  created_work_root="$work_root"
else
  mkdir -p "$work_root"
fi

work_root="$(cd "$work_root" && pwd)"
payload_root="$work_root/payloads"
sftp_container="iris-perf-sftp-$$"
smb_container="iris-perf-samba-$$"
mounted_by_script=""

trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

if [[ "${IRIS_PERF_APP_COPY:-0}" != 1 && "$app_benchmark" != 1 && ( "$skip_smb" != 1 || -z "${IRIS_PERF_SFTP_BASELINE:-}" ) ]]; then
  make_payloads
fi
if [[ "$skip_sftp" != "1" ]]; then
  stage_root="$work_root/stages"
  if [[ "$cifs_stages" == 1 ]]; then
    mkdir "$work_root/samba-share"
    stage_root="$work_root/samba-share/stages"
  fi
  start_sftp
  if [[ "$cifs_stages" == 1 && ( "${IRIS_PERF_APP_COPY:-0}" == 1 || "$app_benchmark" == 1 ) ]]; then
    prepare_known_hosts
  else
    run_sftp_benchmarks
  fi
fi

if [[ "$skip_smb" != "1" ]]; then
  run_smb_benchmarks
fi
