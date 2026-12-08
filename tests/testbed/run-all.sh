#!/usr/bin/env bash
# Runs the test-bed cases with mcp_call.py --check, in an order that keeps each case's preconditions, and prints a
# summary. Usage: tests/testbed/run-all.sh [case ...]; a case name may carry .json. With no arguments it runs every
# case except the manual root-only check. Exits 0 when every case passed or the test bed is absent, 1 when a case
# failed, 2 on bad arguments. It touches only trial-deb13, t-owrt, and the t-* VMs and t-*, tpl@t-* and tpl-scratch volumes it
# creates in pool agent-vms on qemu:///system. The OCR cases run only when VIRTMANAGER_OCR_MODELS names the directory
# scripts/fetch-ocr-models.sh fills, or, without it, when the directory a server with VIRTMANAGER_OCR_DOWNLOAD=1
# fills holds both models; they define t-inst and t-win from the XML files here. The Windows cases run on
# t-win11 when it exists, which tests/testbed/win11/build.sh makes, and leave it shut off; win-network and win-rdp run
# the same way on t-win11net, which create_vm makes (guests.md, "The networked Windows guest"). The transfer cases share and pull
# host files only under the run's work directory.
set -uo pipefail

readonly URI=qemu:///system
readonly POOL=agent-vms
readonly TEMPLATE=tpl-debian13.qcow2
REPO=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd) || exit 1
readonly REPO
readonly TESTBED=${REPO}/tests/testbed
readonly BIN=${REPO}/target/release/virtmanager-mcp

# Prints the directory VIRTMANAGER_OCR_DOWNLOAD=1 makes the server fill, as src/ocrfetch.rs names it, when it holds
# both models.
downloaded_ocr_models() {
  local data=${XDG_DATA_HOME:-}
  [[ ${data} == /* ]] || data=${HOME:-}/.local/share
  local dir=${data}/virtmanager-mcp/ocr-models
  [[ ${dir} == /* && -f ${dir}/text-detection.onnx && -f ${dir}/text-recognition.onnx ]] || return 0
  printf '%s\n' "${dir}"
}

OCR_MODELS=${VIRTMANAGER_OCR_MODELS:-$(downloaded_ocr_models)}
readonly OCR_MODELS
readonly NO_OCR_MODELS="the server has no OCR models: set VIRTMANAGER_OCR_MODELS, or start the server once with \
VIRTMANAGER_OCR_DOWNLOAD=1"

# Units run in this order; each lists the case files it runs, in order.
readonly UNITS=(
  smoke guest-agent-and-snapshots lifecycle-guardrails write-file-mode exec-args transfer-file transfer-push
  transfer-pull transfer-background addresses console-reopen console-stall
  start-vm-waits-for-agent console-closed-on-power-off console-after-start screenshot-region screen-settled
  screen-no-models templates-create cpu-topology templates-hardware templates-seed-raw templates-reset templates-reset-uefi firmware-secure-boot extra-isos display display-password hibernate uefi-vars uefi-vars-outside tpm snapshot-vars snapshot-revert-vars reset-vars-tpm templates-expiry
  templates-expiry-command
  templates-outside-disk manage-lock memory-cap console-log console-generation console-refusals job-wait jobs wait-for owrt-boot owrt-wait owrt-pacing mouse-refusals
  diag-start-capture diag-crash-preserve diag-crash-destroy diag-attribution diag-wait-event diag-stats diag-identity
  diag-hidden
  agent-templates-gating image-disk template-import template-delete template-capture template-capture-races
  screen-installer screen-windows win-exec win-screen win-network win-rdp
)
# Memory the host must have available before an OCR case starts its VM, in MiB: the VM's own plus 1 GiB.
declare -A SCREEN_VM_MIB=(["t-inst"]=2048 ["t-win"]=5120)
declare -A MEMBERS=(
  ["templates-reset"]="templates-reset templates-reset-missing"
  ["templates-reset-uefi"]="templates-reset-uefi templates-reset-saved"
  ["templates-outside-disk"]="templates-outside-disk-setup templates-outside-disk"
  ["display"]="display display-after"
  ["display-password"]="display-password display-clipboard display-spicevmc display-saved display-vnc-managed display-vnc-unmanaged"
  ["agent-templates-gating"]="agent-templates-gating agent-templates-gating-config"
  ["image-disk"]="image-disk-refusals image-disk-cap image-disk image-disk-sparse image-disk-after"
  ["template-import"]="template-import-refusals template-import-caps template-import template-import-vms template-import-uefi-tpm template-import-expiry template-import-eof"
  ["template-capture"]="template-capture-prepare template-capture-refusals template-capture template-capture-count template-capture-after template-captured template-captured-delete template-capture-delete"
  ["template-capture-races"]="template-capture-magic template-capture-magic-header template-capture-races-prepare template-capture-race template-capture-kill template-capture-kill-held template-capture-kill-after template-capture-live template-capture-races-after"
  ["win-rdp"]="win-rdp win-rdp-after"
  ["hibernate"]="hibernate hibernate-after"
  ["uefi-vars"]="uefi-vars uefi-vars-start uefi-vars-guest uefi-vars-reset uefi-vars-virsh uefi-vars-virsh-after uefi-vars-delete uefi-vars-leftover uefi-vars-leftover-after"
  ["tpm"]="tpm-state tpm-state-delete tpm-leftover tpm-leftover-after templates-tpm tpm-refused"
  ["snapshot-vars"]="snapshot-vars snapshot-vars-delete snapshot-vars-leftover snapshot-vars-leftover-journal snapshot-vars-hand snapshot-vars-doctored-prepare snapshot-vars-doctored snapshot-vars-tpm snapshot-vars-tpm-delete"
  ["snapshot-revert-vars"]="snapshot-revert-vars snapshot-revert-vars-journal snapshot-revert-vars-abandon snapshot-revert-vars-abandon-after snapshot-revert-vars-reset-prepare snapshot-revert-vars-reset snapshot-revert-vars-delete snapshot-revert-vars-leftover snapshot-revert-tpm snapshot-revert-tpm-delete"
  ["reset-vars-tpm"]="reset-vars-prepare reset-vars-tools reset-vars-capture reset-vars reset-vars-tpm reset-vars-tpm-reset reset-vars-tpm-keep reset-vars-tpm-delete reset-vars-delete"
  ["jobs"]="jobs jobs-reopen"
  ["diag-stats"]="diag-stats diag-stats-read-only diag-stats-after"
  ["transfer-pull"]="transfer-pull transfer-pull-caps"
  ["transfer-background"]="transfer-background transfer-background-after"
  ["win-exec"]="win-exec win-jobs win-jobs-reopen win-jobs-refusals win-wait win-transfer win-transfer-caps win-push-place win-push-volume"
)
# The pattern of the 128 MiB file the background-transfer case moves both ways, and its SHA-256.
readonly BIG_PATTERN='virtmanager-mcp test bed'
readonly BIG_BYTES=134217728
readonly BIG_SHA256=bfa16ddec123a5b3cfe4f858f57dfd0c1a24563a61948324e8f2a3b01d04ea24
# Memory the host must have available before t-win11 starts, in MiB: its 4 GiB plus 1 GiB.
readonly WIN_VM_MIB=5120
# The same for t-win11net: its 8 GiB plus 1 GiB.
readonly WIN_NET_VM_MIB=9216

declare -A RESULT=()
ORDER=()
WORK=
# The directory of extra-isos's ISOs; set while the case runs.
ISO_DIR=
# Set from the moment win-rdp may have enabled Remote Desktop in t-win11net until win-rdp-after has run, with the config
# that case needs; cleanup then turns Remote Desktop off again before it shuts the VM off.
RDP_ENABLED=
RDP_CONFIG=
PRE_VMS=
PRE_VOLS=
# The VMs carrying the server's owner element before the run: kept test-bed guests and other sessions' VMs. Each counts
# toward manage.max_vms in every config, so run_case raises every cap, and the cap numbers the cases expect, by their
# count.
PRE_OWNED=
PRE_OWNED_COUNT=0

vsh() { virsh -q -c "${URI}" "$@"; }

# Prints the VMs whose persistent definition carries the server's owner element, one per line.
owned_vms() {
  local vm
  while read -r vm; do
    [[ -n ${vm} && -n $(vsh metadata "${vm}" http://virtmanager-mcp/owner/1 --config 2> /dev/null) ]] && echo "${vm}"
  done < <(vsh list --all --name)
}

# Copies config or case file $1 to $2 with each "max_vms = K" in it raised to K + PRE_OWNED_COUNT. That covers the
# config key and the "manage.max_vms = K" a refusal names.
raise_caps() { # src dst
  awk -v n="${PRE_OWNED_COUNT}" '{
    line = $0
    out = ""
    while (match(line, /max_vms = [0-9]+/)) {
      out = out substr(line, 1, RSTART - 1) "max_vms = " (substr(line, RSTART + 10, RLENGTH - 10) + n)
      line = substr(line, RSTART + RLENGTH)
    }
    print out line
  }' "$1" > "$2"
}

skip_all() {
  echo "skipped: $1"
  exit 0
}

unit_of() {
  local name=${1%.json} unit
  for unit in "${UNITS[@]}"; do
    [[ ${unit} == "${name}" ]] && {
      echo "${unit}"
      return 0
    }
    [[ " ${MEMBERS[${unit}]:-} " == *" ${name} "* ]] && {
      echo "${unit}"
      return 0
    }
  done
  return 1
}

record() { # case status [reason]
  [[ -v RESULT[$1] ]] || ORDER+=("$1")
  # A failure stays a failure when a later step of the same case passes.
  [[ ${RESULT[$1]:-} == failed* ]] && return 0
  RESULT[$1]=$2${3:+ ($3)}
  [[ $2 == failed ]] && echo "FAILED: $1${3:+: $3}"
  return 0
}

# Sets CASE_CALLS and CASE_CONFIG to the case file and the config of case $1 and config $2. A relative config is in
# tests/testbed. With owned VMs from before the run, they are copies whose caps raise_caps lifted. Records a failure and
# returns 1 when the copies cannot be made.
case_paths() { # case config
  local name=$1
  CASE_CONFIG=$2
  CASE_CALLS=${TESTBED}/cases/${name}.json
  [[ ${CASE_CONFIG} == /* ]] || CASE_CONFIG=${TESTBED}/${CASE_CONFIG}
  if ((PRE_OWNED_COUNT > 0)); then
    mkdir -p "${WORK}/raised"
    if ! raise_caps "${CASE_CONFIG}" "${WORK}/raised/${name}.toml" || ! raise_caps "${CASE_CALLS}" "${WORK}/raised/${name}.json"; then
      record "${name}" failed "could not raise the caps for the owned VMs from before the run"
      return 1
    fi
    CASE_CONFIG=${WORK}/raised/${name}.toml CASE_CALLS=${WORK}/raised/${name}.json
  fi
}

# Runs one case file under --check, logging to $WORK/logs/<case>.{out,err}.
run_case() { # case config
  local name=$1
  echo "== ${name}"
  case_paths "$@" || return 0
  if python3 -I "${TESTBED}/mcp_call.py" --check "${CASE_CALLS}" -- \
    "${BIN}" --config "${CASE_CONFIG}" > "${WORK}/logs/${name}.out" 2> "${WORK}/logs/${name}.err"; then
    record "${name}" passed
  else
    record "${name}" failed "$(grep -c '^CHECK FAILED: call' "${WORK}/logs/${name}.out") failed check(s), see ${WORK}/logs/${name}.out"
  fi
}

# Starts case $1 under config $2 in the background, as run_case runs it, so that the script can act while its calls run.
# Sets CASE_PID to the client's process ID and CASE_SERVER to its server's, which is the client's only child; finish_case
# $1 waits for it.
start_case() { # case config
  local name=$1 tries
  echo "== ${name}"
  case_paths "$@" || return 1
  python3 -I "${TESTBED}/mcp_call.py" --check "${CASE_CALLS}" -- \
    "${BIN}" --config "${CASE_CONFIG}" > "${WORK}/logs/${name}.out" 2> "${WORK}/logs/${name}.err" &
  CASE_PID=$!
  CASE_SERVER=
  for ((tries = 0; tries < 50; tries++)); do
    CASE_SERVER=$(pgrep -P "${CASE_PID}") && [[ $(readlink "/proc/${CASE_SERVER}/exe") == "${BIN}" ]] && return 0
    sleep 0.1
  done
  record "${name}" failed "no server process started under the client ${CASE_PID}"
  CASE_SERVER=
  return 1
}

# Waits for the case that start_case started and records it like run_case. With $2 set to killed, the case ends because
# its server was killed: it passes when every check it made before then passed and the client could not reach the server.
finish_case() { # case [killed]
  local name=$1 status=0
  wait "${CASE_PID}" || status=$?
  if [[ ${2:-} != killed ]]; then
    if ((status == 0)); then
      record "${name}" passed
    else
      record "${name}" failed "$(grep -c '^CHECK FAILED: call' "${WORK}/logs/${name}.out") failed check(s), see ${WORK}/logs/${name}.out"
    fi
  elif ((status != 0)) && ! grep -q '^CHECK FAILED' "${WORK}/logs/${name}.out" \
    && grep -qE 'server closed stdout|Broken pipe' "${WORK}/logs/${name}.err"; then
    record "${name}" passed
  else
    record "${name}" failed "exit ${status} was not a client that lost its killed server, see ${WORK}/logs/${name}.{out,err}"
  fi
}

# Runs an unchecked helper call list, for set-up steps the server does best.
run_calls() { # config json
  local file=${WORK}/helper.json
  printf '%s\n' "$2" > "${file}"
  python3 -I "${TESTBED}/mcp_call.py" "${file}" -- "${BIN}" --config "${TESTBED}/$1" >> "${WORK}/logs/helpers.out" 2>&1
}

wait_until() { # timeout_secs command...
  local deadline=$((SECONDS + $1))
  shift
  until "$@"; do
    ((SECONDS < deadline)) || return 1
    sleep 2
  done
}

is_state() { [[ $(vsh domstate "$1" 2> /dev/null) == "$2" ]]; }
agent_answers() { vsh qemu-agent-command "$1" '{"execute":"guest-ping"}' > /dev/null 2>&1; }

# Whether systemd in VM $1 has finished booting. The guest agent answers before it has, while the getty and the
# shutdown path a case relies on may still be starting.
boot_finished() {
  local pid state
  pid=$(vsh qemu-agent-command "$1" \
    '{"execute":"guest-exec","arguments":{"path":"/bin/systemctl","arg":["is-system-running"],"capture-output":true}}' \
    2> /dev/null | jq -r '.return.pid') || return 1
  [[ ${pid} =~ ^[0-9]+$ ]] || return 1
  sleep 1
  state=$(vsh qemu-agent-command "$1" "{\"execute\":\"guest-exec-status\",\"arguments\":{\"pid\":${pid}}}" \
    2> /dev/null | jq -r '.return["out-data"] // ""' | base64 -d 2> /dev/null)
  [[ ${state} == running* || ${state} == degraded* ]]
}

trial_ready() {
  if ! is_state trial-deb13 running; then
    vsh start trial-deb13 > /dev/null || return 1
  fi
  wait_until 180 agent_answers trial-deb13 && wait_until 180 boot_finished trial-deb13
}

trial_shut_off() {
  is_state trial-deb13 "shut off" && return 0
  vsh shutdown trial-deb13 > /dev/null || return 1
  wait_until 120 is_state trial-deb13 "shut off"
}

owrt_shut_off() {
  is_state t-owrt running && vsh destroy t-owrt > /dev/null
  wait_until 30 is_state t-owrt "shut off"
}

# t-listed: an unowned VM, defined here and never started.
ensure_listed() {
  vsh dominfo t-listed > /dev/null 2>&1 && return 0
  printf '%s\n' "<domain type='kvm'><name>t-listed</name><memory unit='MiB'>256</memory><vcpu>1</vcpu>" \
    "<os><type arch='x86_64'>hvm</type></os></domain>" > "${WORK}/t-listed.xml"
  vsh define "${WORK}/t-listed.xml" > /dev/null
}

has_vol() { vsh vol-info --pool "${POOL}" "$1" > /dev/null 2>&1; }
vols_named() { vsh vol-list "${POOL}" | awk '{print $1}' | grep -E "$1"; }

# Waits until the VM a case created has expired: the case's reply says "'<vm>' ... expires at <unix time>".
wait_expired() { # case vm
  local at
  at=$(grep -o "VM '$2' .*expires at [0-9]*" "${WORK}/logs/$1.out" | grep -o '[0-9]*$' | head -n 1)
  [[ -n ${at} ]] || return 1
  while (($(date +%s) <= at + 1)); do sleep 2; done
}

unit_trial() { # case
  if trial_ready; then run_case "$1" config.toml; else record "$1" failed "trial-deb13 agent did not answer"; fi
}

unit_console_stall() {
  unit_trial console-stall
  run_calls config.toml '[{"tool":"console_open","args":{"vm":"trial-deb13","force":true}},
    {"tool":"console_write","args":{"vm":"trial-deb13","text":"exit"}},
    {"tool":"console_read","args":{"vm":"trial-deb13","wait_ms":3000}},
    {"tool":"console_close","args":{"vm":"trial-deb13"}}]' || record console-stall failed "could not log root out"
}

unit_console_after_start() {
  if trial_ready && trial_shut_off; then
    run_case console-after-start config.toml
  else
    record console-after-start failed "could not shut trial-deb13 off"
  fi
  trial_ready || record console-after-start failed "trial-deb13 agent did not answer afterwards"
}

unit_templates_reset() {
  ensure_listed || record templates-reset failed "could not define t-listed"
  has_vol tpl-scratch.qcow2 || vsh vol-clone --pool "${POOL}" "${TEMPLATE}" tpl-scratch.qcow2 > /dev/null
  run_case templates-reset config-templates.toml
  vsh vol-delete --pool "${POOL}" tpl-scratch.qcow2 > /dev/null || record templates-reset-missing failed "could not delete tpl-scratch.qcow2"
  run_case templates-reset-missing config-templates.toml
}

unit_templates_reset_uefi() {
  run_case templates-reset-uefi config-templates.toml
  if vsh managedsave t-u > /dev/null; then
    run_case templates-reset-saved config-templates.toml
  else
    record templates-reset-saved failed "virsh managedsave t-u failed"
  fi
}

# Makes t-tpl-raw.img, a raw copy of the template volume, which the template debian13-raw names, then runs the case that
# makes a VM from it and one from the seedless template debian13-noseed, and deletes the volume again. The copy is a
# sparse 3 GiB file; virsh vol-create-from converts it with an XML that names the raw format.
unit_templates_seed_raw() {
  local xml=${WORK}/t-tpl-raw.xml bytes avail
  avail=$(avail_mib)
  if ((avail < 2560)); then
    record templates-seed-raw failed "needs 2560 MiB of available memory; the host has ${avail} MiB"
    return
  fi
  bytes=$(vsh vol-info --bytes --pool "${POOL}" "${TEMPLATE}" | awk '$1 == "Capacity:" { print $2 }')
  if [[ ! ${bytes} =~ ^[0-9]+$ ]]; then
    record templates-seed-raw failed "could not read the size of ${TEMPLATE}"
    return
  fi
  if has_vol t-tpl-raw.img; then
    record templates-seed-raw failed "t-tpl-raw.img already exists; delete it first"
    return
  fi
  printf "<volume><name>t-tpl-raw.img</name><capacity unit='bytes'>%s</capacity><target><format type='raw'/></target></volume>\n" \
    "${bytes}" > "${xml}"
  if ! vsh vol-create-from --pool "${POOL}" --inputpool "${POOL}" "${xml}" "${TEMPLATE}" > /dev/null; then
    record templates-seed-raw failed "could not make t-tpl-raw.img from ${TEMPLATE}"
    return
  fi
  run_case templates-seed-raw config-templates.toml
  vsh vol-delete --pool "${POOL}" t-tpl-raw.img > /dev/null || record templates-seed-raw failed "could not delete t-tpl-raw.img"
}

# Zero-filled ISOs in a directory under /var/tmp, which is on disk, not tmpfs like /tmp, and which the qemu user can
# read, unlike the repository under the home directory: install, drivers and e1 are 1 MiB, and e2 to e4 are 2 to 4 MiB.
# extra-isos reads the directory as ${iso} from vars.json and runs under config-templates.toml with that directory as
# manage.iso_dirs and max_vms = 4; run_case adds the owned VMs from before the run. The case's guest check compares the
# sizes of /dev/sr0 and /dev/sr1 with those of e1 and e3.
unit_extra_isos() {
  local config=${WORK}/config-extra-isos.toml name avail
  local -A mib=([install]=1 [drivers]=1 [e1]=1 [e2]=2 [e3]=3 [e4]=4)
  if ! ISO_DIR=$(mktemp -d /var/tmp/vmm-testbed-isos.XXXXXX) || ! chmod 755 "${ISO_DIR}"; then
    record extra-isos failed "could not make a directory under /var/tmp"
    return
  fi
  for name in "${!mib[@]}"; do
    truncate -s "${mib[${name}]}M" "${ISO_DIR}/${name}.iso" || record extra-isos failed "could not write ${name}.iso"
  done
  if ! sed -e "s|^iso_dirs = \\[\\]\$|iso_dirs = [\"${ISO_DIR}\"]|" -e 's/^max_vms = 3$/max_vms = 4/' \
    "${TESTBED}/config-templates.toml" > "${config}" \
    || ! grep -qxF "iso_dirs = [\"${ISO_DIR}\"]" "${config}" || ! grep -qxF 'max_vms = 4' "${config}"; then
    record extra-isos failed "could not write ${config}"
    rm -rf -- "${ISO_DIR:?}"
    ISO_DIR=
    return
  fi
  printf '{"iso": "%s"}\n' "${ISO_DIR}" > "${WORK}/vars.json"
  avail=$(avail_mib)
  if ((avail >= 1024)); then
    run_case extra-isos "${config}"
  else
    record extra-isos failed "needs 1024 MiB of available memory; the host has ${avail} MiB"
  fi
  rm -rf -- "${ISO_DIR:?}" "${WORK:?}/vars.json"
  ISO_DIR=
}

# The hibernate case leaves t-hb (BIOS), t-hu (UEFI, Secure Boot off) and t-hg (UEFI, Secure Boot off, from the
# debian13-hibernate template, which hibernated and resumed) defined, and this reads their inactive
# definitions with virsh: both have suspend to disk on and suspend to memory off, and t-hu, which libvirt first
# resolved by autoselection and the server then redefined, carries the explicit flash loader and variables template
# and neither the `firmware` attribute nor `<firmware>` features. The second case deletes them. The case runs under
# config-templates.toml with max_vms = 4; run_case adds the owned VMs from before the run.
unit_hibernate() {
  local config=${WORK}/config-hibernate.toml vm xml avail
  if ! sed 's/^max_vms = 3$/max_vms = 4/' "${TESTBED}/config-templates.toml" > "${config}" \
    || ! grep -qxF 'max_vms = 4' "${config}"; then
    record hibernate failed "could not write ${config}"
    return
  fi
  avail=$(avail_mib)
  if ((avail < 1024)); then
    record hibernate failed "needs 1024 MiB of available memory; the host has ${avail} MiB"
    return
  fi
  run_case hibernate "${config}"
  for vm in t-hb t-hu t-hg; do
    xml=${WORK}/${vm}.inactive.xml
    vsh dumpxml --inactive "${vm}" > "${xml}" || {
      record hibernate failed "could not read the definition of ${vm}"
      continue
    }
    [[ $(xmllint --xpath "count(//pm/suspend-to-disk[@enabled='yes'])" "${xml}") == 1 &&
    $(xmllint --xpath "count(//pm/suspend-to-mem[@enabled='no'])" "${xml}") == 1 ]] \
      || record hibernate failed "${vm} has no suspend to disk on and suspend to memory off"
  done
  [[ $(xmllint --xpath "count(//os/loader)" "${WORK}/t-hb.inactive.xml") == 0 ]] \
    || record hibernate failed "t-hb is BIOS and has a loader"
  xml=${WORK}/t-hu.inactive.xml
  [[ $(xmllint --xpath "count(//os/@firmware) + count(//os/firmware)" "${xml}") == 0 &&
  $(xmllint --xpath "string(//os/loader/@type)" "${xml}") == pflash &&
  $(xmllint --xpath "string(//os/loader/@secure)" "${xml}") == no &&
  $(xmllint --xpath "string(//os/loader)" "${xml}") == /*OVMF_CODE*.fd &&
  $(xmllint --xpath "string(//os/nvram/@template)" "${xml}") == /*OVMF_VARS*.fd ]] \
    || record hibernate failed "t-hu does not hold the explicit firmware form, see ${xml}"
  # The redefinition keeps the variables path the first definition named, which is the VM's own file in the pool.
  [[ $(xmllint --xpath "string(//os/nvram)" "${xml}") == "$(pool_path)/t-hu.vars" ]] \
    || record hibernate failed "t-hu's variables are not t-hu.vars in the pool, see ${xml}"
  # The first start recorded the pinned firmware, and the mode, which a loader named by path cannot tell from setup.
  check_firmware_record t-hu off hibernate
  check_firmware_record t-hg off hibernate
  run_case hibernate-after "${config}"
}

# The first twelve bytes a VNC server on 127.0.0.1 port $1 sends, which is its RFB protocol version.
rfb_banner() {
  # shellcheck disable=SC2016 # $0 is the subshell's own argument.
  timeout 5 bash -c 'exec 3<> "/dev/tcp/127.0.0.1/$0" && head -c 12 <&3' "$1" 2> /dev/null
}

# Prints the VNC port of VM $1 in the last describe_vm reply of the display case's log that names it.
logged_vnc_port() {
  awk -v call="### describe_vm {\"vm\": \"$1\"}" '
    /^### / { on = ($0 == call) }
    on && /"port":/ { port = $2; gsub(/[^0-9]/, "", port); last = port }
    END { print last }' "${WORK}/logs/display.out"
}

# display makes t-dv (VNC) and t-db (SPICE and VNC), starts them and leaves them running. This unit then reads each
# VM's VNC port from the case's describe_vm reply and expects the RFB version banner from it; display-after changes
# the displays of the shut-off VMs with set_display and deletes them. Both run under config-templates.toml with
# max_vms = 6; run_case adds the owned VMs from before the run.
unit_display() {
  local config=${WORK}/config-display.toml avail vm port
  if ! sed 's/^max_vms = 3$/max_vms = 6/' "${TESTBED}/config-templates.toml" > "${config}" \
    || ! grep -qxF 'max_vms = 6' "${config}"; then
    record display failed "could not write ${config}"
    return
  fi
  avail=$(avail_mib)
  if ((avail < 2048)); then
    record display failed "needs 2048 MiB of available memory; the host has ${avail} MiB"
    return
  fi
  run_case display "${config}"
  for vm in t-dv t-db; do
    port=$(logged_vnc_port "${vm}")
    if [[ ! ${port} =~ ^[0-9]+$ ]]; then
      record display failed "no VNC port of ${vm} in the describe_vm reply"
    elif [[ $(rfb_banner "${port}") != 'RFB 003.'* ]]; then
      record display failed "${vm} did not answer the RFB handshake on 127.0.0.1:${port}"
    fi
  done
  run_case display-after "${config}"
}

# Defines t-dpw, replacing any earlier definition, as a 128 MiB VM without disks whose devices are $1.
define_dpw() { # devices
  vsh dominfo t-dpw > /dev/null 2>&1 && { vsh undefine t-dpw --managed-save > /dev/null || return 1; }
  printf '%s\n' "<domain type='kvm'><name>t-dpw</name><memory unit='MiB'>128</memory><vcpu>1</vcpu>" \
    "<os><type arch='x86_64' machine='q35'>hvm</type></os><devices>$1</devices></domain>" > "${WORK}/t-dpw.xml"
  vsh define "${WORK}/t-dpw.xml" > /dev/null
}

# display-password and its sibling cases run on t-dpw, a VM they define with virsh and the case config lists in
# allowed_vms and manage_vms, so set_display may act on it. Each case expects set_display to refuse a VM it must not
# change, and this unit then expects the definition untouched. display-password: a VNC display with the password
# testpw, which libvirt returns only with the security info, and which neither a reply nor the definition may lose.
# display-clipboard: a SPICE display with a clipboard rule. display-spicevmc: a SPICE display with a spicevmc channel,
# where VNC is refused and SPICE with VNC is accepted by libvirt. display-saved: a VM with a managed-save image.
# display-vnc-managed and display-vnc-unmanaged: start_vm names the VNC port only where the VM is in manage_vms.
unit_display_password() {
  local config=${WORK}/config-display-password.toml unmanaged=${WORK}/config-display-unmanaged.toml
  local vnc vnc_pw spice quote="'"
  vnc="<graphics type='vnc' autoport='yes' listen='127.0.0.1'><listen type='address' address='127.0.0.1'/></graphics>"
  vnc_pw="${vnc/ listen=/ passwd=${quote}testpw${quote} listen=}"
  spice="<graphics type='spice' autoport='yes'><listen type='address'/>"
  if vsh dominfo t-dpw > /dev/null 2>&1; then
    record display-password failed "t-dpw exists already"
    return
  fi
  sed -e 's/^allowed_vms = \[/allowed_vms = ["t-dpw", /' -e 's/^power_vms = \[/power_vms = ["t-dpw", /' \
    -e 's/^manage_vms = \[/manage_vms = ["t-dpw", /' "${TESTBED}/config-templates.toml" > "${config}" \
    && [[ $(grep -cF '= ["t-dpw", ' "${config}") == 3 ]] \
    && sed '/^manage_vms = /s/"t-dpw", //' "${config}" > "${unmanaged}" \
    && [[ $(grep -cF '= ["t-dpw", ' "${unmanaged}") == 2 ]] || {
    record display-password failed "could not write ${config}"
    return
  }

  define_dpw "${vnc_pw}" || {
    record display-password failed "could not define t-dpw"
    return
  }
  if vsh dumpxml t-dpw --inactive | grep -qF 'passwd='; then
    record display-password failed "libvirt returned the password without the security info"
  fi
  run_case display-password "${config}"
  vsh dumpxml t-dpw --inactive --security-info | grep -qF "passwd='testpw'" \
    || record display-password failed "the password of t-dpw is gone from its definition"

  if define_dpw "${spice}<clipboard copypaste='no'/></graphics>"; then
    run_case display-clipboard "${config}"
    vsh dumpxml t-dpw --inactive | grep -qF "copypaste='no'" \
      || record display-clipboard failed "the clipboard rule of t-dpw is gone from its definition"
  else
    record display-clipboard failed "could not define t-dpw"
  fi

  if define_dpw "${spice}</graphics><audio id='1' type='spice'/><channel type='spicevmc'><target type='virtio' name='com.redhat.spice.0'/></channel>"; then
    run_case display-spicevmc "${config}"
  else
    record display-spicevmc failed "could not define t-dpw"
  fi

  if define_dpw "${vnc}" && vsh start t-dpw > /dev/null && wait_until 60 is_state t-dpw running \
    && vsh managedsave t-dpw > /dev/null && wait_until 60 is_state t-dpw "shut off"; then
    run_case display-saved "${config}"
    vsh dominfo t-dpw | grep -qE '^Managed save: +yes' \
      || record display-saved failed "t-dpw lost its managed-save image"
  else
    record display-saved failed "could not make a managed-save image of t-dpw"
  fi

  # start_vm names the VNC port of a VM the server may manage, and of no other.
  if define_dpw "${vnc}"; then
    run_case display-vnc-managed "${config}"
    vsh destroy t-dpw > /dev/null 2>&1
    run_case display-vnc-unmanaged "${unmanaged}"
    vsh destroy t-dpw > /dev/null 2>&1
  else
    record display-vnc-managed failed "could not define t-dpw"
  fi
  vsh undefine t-dpw --managed-save > /dev/null || record display-password failed "could not undefine t-dpw"
}

# The directory of the pool agent-vms.
pool_path() { vsh pool-dumpxml "${POOL}" | xmllint --xpath 'string(//target/path)' -; }

# Whether pool volume $1 is owned by the user QEMU runs as, which is who libvirt makes a VM's variables file for.
owned_by_qemu() {
  local uid
  uid=$(id -u libvirt-qemu 2> /dev/null || id -u qemu 2> /dev/null) || return 1
  [[ $(vsh vol-dumpxml --pool "${POOL}" "$1" | xmllint --xpath 'string(//target/permissions/owner)' -) == "${uid}" ]]
}

# Prints the attribute $2 of the owner element in the persistent definition of VM $1, empty when it has none. `--config`
# reads the persistent definition, which is where the firmware record goes: a redefinition of a running VM changes only
# that one.
owner_attr() {
  vsh metadata "$1" http://virtmanager-mcp/owner/1 --config 2> /dev/null \
    | xmllint --xpath "string(/*/@$2)" - 2> /dev/null
}

# Checks the firmware record of VM $1 against its persistent definition and the host: the code file path is the one the
# definition's <loader> names, the hash is the file's `sha256sum`, and the Secure Boot mode is $2. Records a failure
# under case $3.
check_firmware_record() { # vm mode case
  local vm=$1 mode=$2 name=$3 xml=${WORK}/$1.record.xml code sum
  vsh dumpxml --inactive "${vm}" > "${xml}" || {
    record "${name}" failed "could not read the definition of ${vm}"
    return
  }
  code=$(xmllint --xpath "string(//os/loader)" "${xml}")
  [[ $(owner_attr "${vm}" secure_boot) == "${mode}" ]] \
    || record "${name}" failed "${vm}'s owner element does not say secure_boot='${mode}'"
  [[ -n ${code} && $(owner_attr "${vm}" firmware_code) == "${code}" ]] \
    || record "${name}" failed "${vm}'s firmware_code is not the definition's loader '${code}'"
  sum=$(sha256sum -- "${code}" | cut -d' ' -f1)
  [[ -n ${sum} && $(owner_attr "${vm}" firmware_sha256) == "${sum}" ]] \
    || record "${name}" failed "${vm}'s firmware_sha256 is not the SHA-256 of ${code}"
  # The redefinition kept the rest of the definition: the variables are still the pool's file.
  [[ $(xmllint --xpath "string(//os/nvram)" "${xml}") == "$(pool_path)/${vm}.vars" ]] \
    || record "${name}" failed "${vm}'s variables moved after the record, see ${xml}"
}

# Checks that the owner element of VM $1 carries secure_boot='$2' and no firmware record. Records a failure under case $3.
check_no_firmware_record() { # vm mode case
  [[ $(owner_attr "$1" secure_boot) == "$2" ]] \
    || record "$3" failed "$1's owner element does not say secure_boot='$2'"
  [[ -z $(owner_attr "$1" firmware_code)$(owner_attr "$1" firmware_sha256) ]] \
    || record "$3" failed "$1 carries a firmware record"
}

# UEFI variables in the pool. The files appear in the pool listing without a refresh from here, because the server
# rescans the pool after a start; before a VM's first start there is no file, even after a refresh. t-uv is made by
# create_vm and only started and stopped, t-uvg comes from a template and keeps a variable the guest writes across a
# shutdown and start, and both files go with their VMs. A t-lv.vars made here with virsh makes create_vm and
# create_vm_from_template refuse t-lv for UEFI, names it and the command that removes it, and a create works once it
# is removed. The owner element of t-uv, made by create_vm, holds its Secure Boot mode and no firmware record before its
# first start; the server's start adds the record, whose hash equals `sha256sum` of the code file, and t-uvg, from a
# template, gets one too, and keeps it through a `reset_vm` of the running VM. t-uvv is started first with `virsh
# start`, so the server's later start of it records nothing.
# The case runs under config-templates.toml with max_vms = 4; run_case adds the owned VMs from before the run.
unit_uefi_vars() {
  local config=${WORK}/config-uefi-vars.toml xml=${WORK}/t-uv.inactive.xml vm avail left
  if ! sed 's/^max_vms = 3$/max_vms = 4/' "${TESTBED}/config-templates.toml" > "${config}" \
    || ! grep -qxF 'max_vms = 4' "${config}"; then
    record uefi-vars failed "could not write ${config}"
    return
  fi
  avail=$(avail_mib)
  if ((avail < 1024)); then
    record uefi-vars failed "needs 1024 MiB of available memory; the host has ${avail} MiB"
    return
  fi
  run_case uefi-vars "${config}"
  vsh pool-refresh "${POOL}" > /dev/null || record uefi-vars failed "could not refresh the pool"
  has_vol t-uv.vars && record uefi-vars failed "t-uv.vars exists before the VM's first start"
  if vsh dumpxml --inactive t-uv > "${xml}"; then
    [[ $(xmllint --xpath "string(//os/@firmware)" "${xml}") == efi &&
    $(xmllint --xpath "string(//os/nvram)" "${xml}") == "$(pool_path)/t-uv.vars" &&
    $(xmllint --xpath "string(//os/nvram/@format)" "${xml}") == raw ]] \
      || record uefi-vars failed "t-uv's variables are not t-uv.vars in the pool, see ${xml}"
  else
    record uefi-vars failed "could not read the definition of t-uv"
  fi
  check_no_firmware_record t-uv off uefi-vars
  run_case uefi-vars-start "${config}"
  check_firmware_record t-uv off uefi-vars-start
  has_vol t-uv.vars || record uefi-vars-start failed "t-uv.vars is not in the pool listing after the first start"
  owned_by_qemu t-uv.vars || record uefi-vars-start failed "t-uv.vars is not owned by the QEMU user"
  [[ ! -e /var/lib/libvirt/qemu/nvram/t-uv_VARS.fd ]] \
    || record uefi-vars-start failed "t-uv has variables in libvirt's own nvram directory"
  run_case uefi-vars-guest "${config}"
  has_vol t-uvg.vars || record uefi-vars-guest failed "t-uvg.vars is not in the pool listing after the first start"
  owned_by_qemu t-uvg.vars || record uefi-vars-guest failed "t-uvg.vars is not owned by the QEMU user"
  check_firmware_record t-uvg on uefi-vars-guest
  run_case uefi-vars-reset "${config}"
  # A reset of the running, recorded t-uvg rewrites its owner element from the persistent definition, so the record
  # survives and only the generation moves on.
  check_firmware_record t-uvg on uefi-vars-reset
  [[ $(owner_attr t-uvg generation) == 2 ]] \
    || record uefi-vars-reset failed "t-uvg's owner element does not say generation='2' after the reset"
  run_case uefi-vars-virsh "${config}"
  check_no_firmware_record t-uvv setup uefi-vars-virsh
  if vsh start t-uvv > /dev/null; then
    wait_until 30 is_state t-uvv running || record uefi-vars-virsh failed "t-uvv did not start with virsh"
    vsh destroy t-uvv > /dev/null || record uefi-vars-virsh failed "could not stop t-uvv"
  else
    record uefi-vars-virsh failed "virsh could not start t-uvv"
  fi
  vsh pool-refresh "${POOL}" > /dev/null
  has_vol t-uvv.vars || record uefi-vars-virsh failed "t-uvv.vars is not in the pool after virsh start"
  run_case uefi-vars-virsh-after "${config}"
  check_no_firmware_record t-uvv setup uefi-vars-virsh-after
  run_case uefi-vars-delete "${config}"
  vsh pool-refresh "${POOL}" > /dev/null || record uefi-vars-delete failed "could not refresh the pool"
  for vm in t-uv t-uvg t-uvv; do
    has_vol "${vm}.vars" && record uefi-vars-delete failed "${vm}.vars remains after delete_vm"
    [[ ! -e /var/lib/libvirt/qemu/nvram/${vm}_VARS.fd ]] \
      || record uefi-vars-delete failed "${vm}_VARS.fd remains in libvirt's nvram directory"
  done
  if ! vsh vol-create-as "${POOL}" t-lv.vars 1M --format raw > /dev/null; then
    record uefi-vars-leftover failed "could not make t-lv.vars"
    return
  fi
  run_case uefi-vars-leftover "${config}"
  left=$(vols_named '^t-lv')
  [[ ${left} == t-lv.vars ]] || record uefi-vars-leftover failed "volumes of t-lv remain besides t-lv.vars: ${left//$'\n'/ }"
  vsh dominfo t-lv > /dev/null 2>&1 && record uefi-vars-leftover failed "a VM named t-lv exists"
  vsh vol-delete --pool "${POOL}" t-lv.vars > /dev/null || record uefi-vars-leftover failed "could not delete t-lv.vars"
  run_case uefi-vars-leftover-after "${config}"
  has_vol t-lv.vars && record uefi-vars-leftover-after failed "t-lv.vars remains after delete_vm"
  vsh pool-refresh "${POOL}" > /dev/null
  has_vol t-lv.vars && record uefi-vars-leftover-after failed "t-lv.vars remains after delete_vm and a refresh"
}

# uefi-vars-outside: t-nv, a UEFI VM defined here with its variables file in libvirt's own nvram directory, outside the
# pool, and never started, so no file exists there to leave behind. The case grants it through manage_vms and deletes it.
unit_uefi_vars_outside() {
  local config=${WORK}/config-uefi-vars-outside.toml
  printf '%s\n' "<domain type='kvm'><name>t-nv</name><memory unit='MiB'>256</memory><vcpu>1</vcpu>" \
    "<os><type arch='x86_64' machine='q35'>hvm</type>" \
    "<loader readonly='yes' type='pflash'>/usr/share/OVMF/OVMF_CODE_4M.fd</loader>" \
    "<nvram template='/usr/share/OVMF/OVMF_VARS_4M.fd'>/var/lib/libvirt/qemu/nvram/t-nv_VARS.fd</nvram>" \
    "</os><features><acpi/></features></domain>" > "${WORK}/t-nv.xml"
  vsh define "${WORK}/t-nv.xml" > /dev/null || {
    record uefi-vars-outside failed "could not define t-nv"
    return
  }
  if ! sed -e 's/^allowed_vms = \[/allowed_vms = ["t-nv", /' -e 's/^manage_vms = \[/manage_vms = ["t-nv", /' \
    "${TESTBED}/config-templates.toml" > "${config}" || ! grep -qF 'manage_vms = ["t-nv", ' "${config}"; then
    record uefi-vars-outside failed "could not write ${config}"
    return
  fi
  run_case uefi-vars-outside "${config}"
  vsh dominfo t-nv > /dev/null 2>&1 && record uefi-vars-outside failed "t-nv is still defined"
}

# Whether pool volume $1 is owned by the user and group swtpm runs as, with mode 0600, which libvirt needs to start a VM
# whose TPM state is that file.
owned_by_swtpm() {
  local ids xml
  ids=$(getent passwd swtpm | cut -d: -f3,4) && [[ -n ${ids} ]] || return 1
  xml=$(vsh vol-dumpxml --pool "${POOL}" "$1") || return 1
  [[ $(xmllint --xpath 'string(//target/permissions/owner)' - <<< "${xml}") == "${ids%%:*}" &&
  $(xmllint --xpath 'string(//target/permissions/group)' - <<< "${xml}") == "${ids##*:}" &&
  $(xmllint --xpath 'string(//target/permissions/mode)' - <<< "${xml}") == 0600 ]]
}

# The result of tests/testbed/tpm-gate.sh, which runs once: empty before it ran, then passed or failed.
TPM_GATE=

# Runs the TPM gate the first time and records it, and succeeds when a VM with a TPM state file in the pool starts here.
tpm_gate_passes() {
  if [[ -z ${TPM_GATE} ]]; then
    echo "== tpm-gate"
    if "${TESTBED}/tpm-gate.sh" > "${WORK}/logs/tpm-gate.out" 2>&1; then
      TPM_GATE=passed
      record tpm-gate passed
    else
      TPM_GATE=failed
      record tpm-gate skipped "a VM with its TPM state in the pool does not start on this host, see ${WORK}/logs/tpm-gate.out"
    fi
  fi
  [[ ${TPM_GATE} == passed ]]
}

# TPM state in the pool. The gate decides which cases run. When it passes, create_vm makes the UEFI VM t-tp, whose
# definition names <pool>/t-tp.tpm, a volume owned by the swtpm user with mode 0600 that exists before the first start;
# the VM starts twice, and delete_vm leaves no volume. templates-tpm makes VMs from templates with a TPM, without
# the template's TPM and with a TPM the call adds: the first guest has /dev/tpmrm0, and no TPM volume remains after
# the deletions. A t-tl.tpm made here with virsh makes create_vm refuse t-tl and
# name it, and a create works once it is removed. When the gate fails, the refusal case runs instead: create_vm
# succeeds, start_vm is refused with the AppArmor rule, and delete_vm removes the state. The case runs under
# config-templates.toml with max_vms = 4; run_case adds the owned VMs from before the run.
unit_tpm() {
  local config=${WORK}/config-tpm.toml xml=${WORK}/t-tp.inactive.xml avail left reason name
  if ! sed 's/^max_vms = 3$/max_vms = 4/' "${TESTBED}/config-templates.toml" > "${config}" \
    || ! grep -qxF 'max_vms = 4' "${config}"; then
    record tpm-state failed "could not write ${config}"
    return
  fi
  avail=$(avail_mib)
  if ((avail < 1024)); then
    record tpm-state failed "needs 1024 MiB of available memory; the host has ${avail} MiB"
    return
  fi
  if ! tpm_gate_passes; then
    reason="the TPM gate fails on this host"
    for name in tpm-state tpm-state-delete tpm-leftover tpm-leftover-after templates-tpm; do record "${name}" skipped "${reason}"; done
    run_case tpm-refused "${config}"
    vsh pool-refresh "${POOL}" > /dev/null || record tpm-refused failed "could not refresh the pool"
    has_vol t-tpr.tpm && record tpm-refused failed "t-tpr.tpm remains after delete_vm"
    return
  fi
  record tpm-refused skipped "the TPM gate passes, so there is no refusal to check"
  run_case tpm-state "${config}"
  has_vol t-tp.tpm || record tpm-state failed "t-tp.tpm is not in the pool"
  owned_by_swtpm t-tp.tpm || record tpm-state failed "t-tp.tpm is not owned by the swtpm user with mode 0600"
  if vsh dumpxml --inactive t-tp > "${xml}"; then
    [[ $(xmllint --xpath "string(//tpm/backend/source/@type)" "${xml}") == file &&
    $(xmllint --xpath "string(//tpm/backend/source/@path)" "${xml}") == "$(pool_path)/t-tp.tpm" ]] \
      || record tpm-state failed "t-tp's TPM state is not t-tp.tpm in the pool, see ${xml}"
  else
    record tpm-state failed "could not read the definition of t-tp"
  fi
  owned_by_swtpm t-tp.tpm || record tpm-state failed "t-tp.tpm is not owned by the swtpm user with mode 0600 after the starts"
  run_case tpm-state-delete "${config}"
  vsh pool-refresh "${POOL}" > /dev/null || record tpm-state-delete failed "could not refresh the pool"
  has_vol t-tp.tpm && record tpm-state-delete failed "t-tp.tpm remains after delete_vm"
  if ! vsh vol-create-as "${POOL}" t-tl.tpm 1M --format raw > /dev/null; then
    record tpm-leftover failed "could not make t-tl.tpm"
    return
  fi
  run_case tpm-leftover "${config}"
  left=$(vols_named '^t-tl')
  [[ ${left} == t-tl.tpm ]] || record tpm-leftover failed "volumes of t-tl remain besides t-tl.tpm: ${left//$'\n'/ }"
  vsh dominfo t-tl > /dev/null 2>&1 && record tpm-leftover failed "a VM named t-tl exists"
  vsh vol-delete --pool "${POOL}" t-tl.tpm > /dev/null || record tpm-leftover failed "could not delete t-tl.tpm"
  run_case tpm-leftover-after "${config}"
  vsh pool-refresh "${POOL}" > /dev/null
  has_vol t-tl.tpm && record tpm-leftover-after failed "t-tl.tpm remains after delete_vm"
  run_case templates-tpm "${config}"
  vsh pool-refresh "${POOL}" > /dev/null || record templates-tpm failed "could not refresh the pool"
  for name in t-tg t-tg2 t-tg3; do
    has_vol "${name}.tpm" && record templates-tpm failed "${name}.tpm remains after delete_vm"
  done
}

# Whether pool volumes $1 and $2 hold the same bytes. They are read with virsh vol-download, since the pool files are
# not readable by this account.
vols_equal() {
  local one=${WORK}/vol-one.bin two=${WORK}/vol-two.bin status
  rm -f -- "${one:?}" "${two:?}"
  vsh vol-download --pool "${POOL}" "$1" "${one}" > /dev/null && vsh vol-download --pool "${POOL}" "$2" "${two}" > /dev/null \
    && cmp -s -- "${one}" "${two}"
  status=$?
  rm -f -- "${one:?}" "${two:?}"
  return "${status}"
}

# Snapshots keep variables and TPM state. t-sv, a UEFI VM made by create_vm and started once so that libvirt makes
# t-sv.vars, is snapshotted while shut off: the pool gets t-sv@s1.vars, owned by the QEMU user and equal to t-sv.vars.
# snapshot_delete removes it. Two snapshots are made again, and run-all.sh adds a copy of a snapshot that does not exist,
# a name that only a revert's journal has, and t-svb@s1.vars, another VM's volume that must stay. snapshot_delete of the
# missing snapshot removes its copy, and delete_vm removes the rest with the VM but not t-svb@s1.vars. t-hf, defined
# here with firmware='efi' and no <nvram> path, for which libvirt picks a path in its own directory at the define, is
# snapshotted with the note that no variables were saved, because the server did not create it. A UEFI VM whose variables
# file holds a qcow2 header with a backing file is refused (check_doctored_vars_snapshot).
# With the TPM gate passing, t-sp also gets t-sp@s1.tpm, owned by the swtpm user, and delete_vm removes both copies.
# Runs under config-templates.toml with max_vms = 4 and t-hf granted through allowed_vms and manage_vms.
unit_snapshot_vars() {
  local config=${WORK}/config-snapshot-vars.toml xml=${WORK}/t-hf.xml avail left
  if ! sed -e 's/^max_vms = 3$/max_vms = 4/' -e 's/^allowed_vms = \[/allowed_vms = ["t-hf", /' \
    -e 's/^manage_vms = \[/manage_vms = ["t-hf", /' "${TESTBED}/config-templates.toml" > "${config}" \
    || ! grep -qxF 'max_vms = 4' "${config}" || ! grep -qF 'manage_vms = ["t-hf", ' "${config}"; then
    record snapshot-vars failed "could not write ${config}"
    return
  fi
  avail=$(avail_mib)
  if ((avail < 1024)); then
    record snapshot-vars failed "needs 1024 MiB of available memory; the host has ${avail} MiB"
    return
  fi
  run_case snapshot-vars "${config}"
  vsh pool-refresh "${POOL}" > /dev/null || record snapshot-vars failed "could not refresh the pool"
  has_vol t-sv@s1.vars || record snapshot-vars failed "t-sv@s1.vars is not in the pool"
  has_vol t-sv@s1.tpm && record snapshot-vars failed "t-sv@s1.tpm exists for a VM without a TPM"
  owned_by_qemu t-sv@s1.vars || record snapshot-vars failed "t-sv@s1.vars is not owned by the QEMU user"
  vols_equal t-sv.vars t-sv@s1.vars || record snapshot-vars failed "t-sv@s1.vars differs from t-sv.vars"
  run_case snapshot-vars-delete "${config}"
  vsh pool-refresh "${POOL}" > /dev/null || record snapshot-vars-delete failed "could not refresh the pool"
  for left in t-sv@s1.vars t-sv@s2.vars; do
    has_vol "${left}" || record snapshot-vars-delete failed "${left} is not in the pool"
  done
  if ! vsh vol-clone --pool "${POOL}" t-sv.vars t-sv@gone.vars > /dev/null \
    || ! vsh vol-clone --pool "${POOL}" t-sv.vars t-svb@s1.vars > /dev/null; then
    record snapshot-vars-leftover failed "could not clone t-sv.vars into the leftover copies"
    return
  fi
  run_case snapshot-vars-leftover "${config}"
  if ! vsh vol-clone --pool "${POOL}" t-sv.vars 't-sv@@revert@s1.vars' > /dev/null; then
    record snapshot-vars-leftover-journal failed "could not clone t-sv.vars into the journal"
    return
  fi
  run_case snapshot-vars-leftover-journal "${config}"
  vsh pool-refresh "${POOL}" > /dev/null || record snapshot-vars-leftover failed "could not refresh the pool"
  left=$(vols_named '^t-sv')
  [[ ${left} == t-svb@s1.vars ]] \
    || record snapshot-vars-leftover failed "volumes of t-sv remain besides t-svb@s1.vars: ${left//$'\n'/ }"
  vsh vol-delete --pool "${POOL}" t-svb@s1.vars > /dev/null || record snapshot-vars-leftover failed "could not delete t-svb@s1.vars"
  vsh dominfo t-sv > /dev/null 2>&1 && record snapshot-vars-leftover failed "t-sv is still defined"

  if ! vsh vol-create-as "${POOL}" t-hf.qcow2 64M --format qcow2 > /dev/null; then
    record snapshot-vars-hand failed "could not make t-hf.qcow2"
    return
  fi
  printf '%s\n' "<domain type='kvm'><name>t-hf</name><memory unit='MiB'>128</memory><vcpu>1</vcpu>" \
    "<os firmware='efi'><type arch='x86_64' machine='q35'>hvm</type></os><features><acpi/></features>" \
    "<devices><disk type='file' device='disk'><driver name='qemu' type='qcow2'/>" \
    "<source file='$(pool_path)/t-hf.qcow2'/><target dev='vda' bus='virtio'/></disk></devices></domain>" > "${xml}"
  if vsh define "${xml}" > /dev/null; then
    [[ $(vsh dumpxml --inactive t-hf | xmllint --xpath 'string(//os/nvram)' -) != "$(pool_path)/t-hf.vars" ]] \
      || record snapshot-vars-hand failed "t-hf keeps its variables in the pool, so it is not the case to test"
    run_case snapshot-vars-hand "${config}"
    vsh pool-refresh "${POOL}" > /dev/null
    left=$(vols_named '^t-hf')
    [[ ${left} == t-hf.qcow2 ]] || record snapshot-vars-hand failed "volumes of t-hf besides t-hf.qcow2: ${left//$'\n'/ }"
    vsh undefine t-hf --nvram --snapshots-metadata > /dev/null || record snapshot-vars-hand failed "could not undefine t-hf"
  else
    record snapshot-vars-hand failed "could not define t-hf"
  fi
  vsh vol-delete --pool "${POOL}" t-hf.qcow2 > /dev/null || record snapshot-vars-hand failed "could not delete t-hf.qcow2"

  check_doctored_vars_snapshot "${config}"

  if ! tpm_gate_passes; then
    for left in snapshot-vars-tpm snapshot-vars-tpm-delete; do record "${left}" skipped "the TPM gate fails on this host"; done
    return
  fi
  run_case snapshot-vars-tpm "${config}"
  vsh pool-refresh "${POOL}" > /dev/null || record snapshot-vars-tpm failed "could not refresh the pool"
  has_vol t-sp@s1.tpm || record snapshot-vars-tpm failed "t-sp@s1.tpm is not in the pool"
  has_vol t-sp@s1.vars || record snapshot-vars-tpm failed "t-sp@s1.vars is not in the pool"
  owned_by_swtpm t-sp@s1.tpm || record snapshot-vars-tpm failed "t-sp@s1.tpm is not owned by the swtpm user with mode 0600"
  owned_by_qemu t-sp@s1.vars || record snapshot-vars-tpm failed "t-sp@s1.vars is not owned by the QEMU user"
  vols_equal t-sp.tpm t-sp@s1.tpm || record snapshot-vars-tpm failed "t-sp@s1.tpm differs from t-sp.tpm"
  run_case snapshot-vars-tpm-delete "${config}"
  vsh pool-refresh "${POOL}" > /dev/null || record snapshot-vars-tpm-delete failed "could not refresh the pool"
  left=$(vols_named '^t-sp')
  [[ -z ${left} ]] || record snapshot-vars-tpm-delete failed "volumes of t-sp remain: ${left//$'\n'/ }"
}

# snapshot-vars-doctored: the guest writes its own variables file, and with Secure Boot off nothing stops it from writing the
# header of a qcow2 image that names a backing file into it, after which libvirt reports t-sd.vars as that image. The copy
# a snapshot makes would follow the backing file, so snapshot_create must refuse and leave no t-sd@s1.vars. The prepare case
# makes t-sd (UEFI, started once so that libvirt makes t-sd.vars) and shuts it off; this script writes the header as the
# template-capture-vars case does, from the host, and logs what libvirt reports. $1 is the unit's config.
check_doctored_vars_snapshot() { # config
  local header=${WORK}/t-sd-vars-header.bin probe fmt backing left
  run_case snapshot-vars-doctored-prepare "$1"
  if make_backing_header "${header}" \
    && vsh pool-refresh "${POOL}" > /dev/null \
    && vsh vol-upload --pool "${POOL}" t-sd.vars "${header}" > /dev/null \
    && vsh pool-refresh "${POOL}" > /dev/null; then
    probe=$(vsh vol-dumpxml --pool "${POOL}" t-sd.vars)
    fmt=$(xmllint --xpath 'string(//target/format/@type)' - <<< "${probe}")
    backing=$(xmllint --xpath 'string(//backingStore/path)' - <<< "${probe}")
    echo "libvirt reports t-sd.vars after the header write and a rescan: format '${fmt}', backing file '${backing}', capacity $(xmllint --xpath 'string(//capacity)' - <<< "${probe}")" \
      | tee -a "${WORK}/logs/snapshot-vars-doctored.out"
    run_case snapshot-vars-doctored "$1"
    vsh pool-refresh "${POOL}" > /dev/null || record snapshot-vars-doctored failed "could not refresh the pool"
    has_vol t-sd@s1.vars && record snapshot-vars-doctored failed "the refused snapshot left t-sd@s1.vars"
    left=$(vols_named '^t-sd')
    [[ -z ${left} ]] || record snapshot-vars-doctored failed "volumes of t-sd remain: ${left//$'\n'/ }"
  else
    record snapshot-vars-doctored failed "could not write the doctored header into t-sd.vars"
  fi
  rm -f -- "${header:?}"
}

# Snapshot revert with a journal. t-rv, a UEFI VM from debian13-uefi, gets a guest variable A, a snapshot s1 and a
# variable B; a revert of the running VM is refused, and after stop_vm the revert leaves A and not B. Then run-all.sh
# plays the part of a revert that was cut short, with `virsh vol-clone` of t-rv.vars as the journal t-rv@@revert@s1.vars:
# start_vm, snapshot_create, configure_vm and snapshot_delete refuse naming s1, the read-only calls show the journal, and
# a repeated snapshot_revert completes. After a variable C and snapshot_delete of s1, a second journal, cloned from a copy
# of the variables as they were with A alone, is rolled back by abandon: t-rv.vars equals that copy again, and C is gone.
# A third journal goes with delete_vm. The copy is named t-rv@@keep.vars, which no tool derives, and is deleted here.
# Runs under config-templates.toml with max_vms = 4.
unit_snapshot_revert_vars() {
  local config=${WORK}/config-snapshot-revert.toml avail left journal='t-rv@@revert@s1.vars' keep='t-rv@@keep.vars'
  if ! sed 's/^max_vms = 3$/max_vms = 4/' "${TESTBED}/config-templates.toml" > "${config}" \
    || ! grep -qxF 'max_vms = 4' "${config}"; then
    record snapshot-revert-vars failed "could not write ${config}"
    return
  fi
  avail=$(avail_mib)
  if ((avail < 1024)); then
    record snapshot-revert-vars failed "needs 1024 MiB of available memory; the host has ${avail} MiB"
    return
  fi
  run_case snapshot-revert-vars "${config}"
  vsh pool-refresh "${POOL}" > /dev/null || record snapshot-revert-vars failed "could not refresh the pool"
  has_vol t-rv@s1.vars || record snapshot-revert-vars failed "t-rv@s1.vars is not in the pool"
  has_vol "${journal}" && record snapshot-revert-vars failed "the journal remains after a whole revert"
  owned_by_qemu t-rv.vars || record snapshot-revert-vars failed "t-rv.vars is not owned by the QEMU user after the revert"
  if ! vsh vol-clone --pool "${POOL}" t-rv.vars "${journal}" > /dev/null \
    || ! vsh vol-clone --pool "${POOL}" t-rv.vars "${keep}" > /dev/null; then
    record snapshot-revert-vars-journal failed "could not clone t-rv.vars into the journal"
    return
  fi
  run_case snapshot-revert-vars-journal "${config}"
  vsh pool-refresh "${POOL}" > /dev/null || record snapshot-revert-vars-journal failed "could not refresh the pool"
  has_vol "${journal}" && record snapshot-revert-vars-journal failed "the journal remains after the repeated revert"
  has_vol t-rv@s1.vars && record snapshot-revert-vars-journal failed "t-rv@s1.vars remains after snapshot_delete"
  vols_equal t-rv.vars "${keep}" && record snapshot-revert-vars-journal failed "t-rv.vars did not change when C was written"
  if ! vsh vol-clone --pool "${POOL}" "${keep}" "${journal}" > /dev/null; then
    record snapshot-revert-vars-abandon failed "could not clone ${keep} into the journal"
    return
  fi
  run_case snapshot-revert-vars-abandon "${config}"
  vsh pool-refresh "${POOL}" > /dev/null || record snapshot-revert-vars-abandon failed "could not refresh the pool"
  has_vol "${journal}" && record snapshot-revert-vars-abandon failed "the journal remains after abandon"
  vols_equal t-rv.vars "${keep}" || record snapshot-revert-vars-abandon failed "t-rv.vars differs from the journal's content after abandon"
  owned_by_qemu t-rv.vars || record snapshot-revert-vars-abandon failed "t-rv.vars is not owned by the QEMU user after abandon"
  run_case snapshot-revert-vars-abandon-after "${config}"
  run_case snapshot-revert-vars-reset-prepare "${config}"
  if ! vsh vol-clone --pool "${POOL}" t-rv.vars "${journal}" > /dev/null; then
    record snapshot-revert-vars-reset failed "could not clone t-rv.vars into the journal"
    return
  fi
  run_case snapshot-revert-vars-reset "${config}"
  vsh pool-refresh "${POOL}" > /dev/null || record snapshot-revert-vars-reset failed "could not refresh the pool"
  for left in "${journal}" t-rv@s2.vars; do
    has_vol "${left}" && record snapshot-revert-vars-reset failed "${left} remains after reset_vm"
  done
  if ! vsh vol-clone --pool "${POOL}" t-rv.vars "${journal}" > /dev/null; then
    record snapshot-revert-vars-delete failed "could not clone t-rv.vars into the journal"
    return
  fi
  run_case snapshot-revert-vars-delete "${config}"
  vsh pool-refresh "${POOL}" > /dev/null || record snapshot-revert-vars-delete failed "could not refresh the pool"
  left=$(vols_named '^t-rv')
  [[ ${left} == "${keep}" ]] || record snapshot-revert-vars-delete failed "volumes of t-rv remain besides ${keep}: ${left//$'\n'/ }"
  vsh dominfo t-rv > /dev/null 2>&1 && record snapshot-revert-vars-delete failed "t-rv is still defined"
  # A snapshot copy and a journal of the deleted VM, which a new VM of the name must not meet.
  if ! vsh vol-clone --pool "${POOL}" "${keep}" t-rv@s9.vars > /dev/null \
    || ! vsh vol-clone --pool "${POOL}" "${keep}" 't-rv@@revert@s9.tpm' > /dev/null; then
    record snapshot-revert-vars-leftover failed "could not clone ${keep} into the leftovers"
    return
  fi
  run_case snapshot-revert-vars-leftover "${config}"
  vsh pool-refresh "${POOL}" > /dev/null || record snapshot-revert-vars-leftover failed "could not refresh the pool"
  vsh dominfo t-rv > /dev/null 2>&1 && record snapshot-revert-vars-leftover failed "t-rv exists although the create was refused"
  for left in t-rv@s9.vars 't-rv@@revert@s9.tpm' "${keep}"; do
    vsh vol-delete --pool "${POOL}" "${left}" > /dev/null || record snapshot-revert-vars-leftover failed "could not delete ${left}"
  done

  # The TPM part needs the TPM gate, and a guest that can install tpm2-tools, which takes the network.
  if ! tpm_gate_passes; then
    for left in snapshot-revert-tpm snapshot-revert-tpm-delete; do record "${left}" skipped "the TPM gate fails on this host"; done
    return
  fi
  if ! curl -fsI --max-time 10 http://deb.debian.org/debian/ > /dev/null 2>&1; then
    for left in snapshot-revert-tpm snapshot-revert-tpm-delete; do
      record "${left}" skipped "the host cannot reach deb.debian.org, so the guest cannot install tpm2-tools"
    done
    return
  fi
  run_case snapshot-revert-tpm "${config}"
  vsh pool-refresh "${POOL}" > /dev/null || record snapshot-revert-tpm failed "could not refresh the pool"
  has_vol t-rt@s1.tpm || record snapshot-revert-tpm failed "t-rt@s1.tpm is not in the pool"
  owned_by_swtpm t-rt.tpm || record snapshot-revert-tpm failed "t-rt.tpm is not owned by the swtpm user with mode 0600 after the revert"
  owned_by_qemu t-rt.vars || record snapshot-revert-tpm failed "t-rt.vars is not owned by the QEMU user after the revert"
  has_vol 't-rt@@revert@s1.tpm' && record snapshot-revert-tpm failed "the TPM journal remains after a whole revert"
  has_vol 't-rt@@revert@s1.vars' && record snapshot-revert-tpm failed "the variables journal remains after a whole revert"
  run_case snapshot-revert-tpm-delete "${config}"
  vsh pool-refresh "${POOL}" > /dev/null || record snapshot-revert-tpm-delete failed "could not refresh the pool"
  left=$(vols_named '^t-rt')
  [[ -z ${left} ]] || record snapshot-revert-tpm-delete failed "volumes of t-rt remain: ${left//$'\n'/ }"
}

# reset-vars-tpm: what reset_vm returns besides the disks. The prepare case makes t-rvs from debian13-uefi, has its guest
# write the EFI variable ResetMark and nothing else, so that the capture copies a fresh VM from the compressed image.
# With the TPM gate passing and the network reachable, the tools case first installs tpm2-tools in t-rvs. The capture
# case captures it as t-rvcap and deletes it. reset-vars.json makes t-rvc from t-rvcap and t-rvd from debian13-uefi, writes the variable
# ResetOwn in each and resets them: ResetOwn is gone, ResetMark stays in t-rvc, and both boot with Secure Boot on. The
# TPM cases make t-rvt from t-rvcap with a TPM and a persistent object, and this unit reads the endorsement key's hash
# from the log, then the UUID and the content of t-rvt.tpm. The reset case runs while this unit polls libvirt, which
# must list t-rvt with its UUID throughout; afterwards the object is gone, the key differs, the UUID is the same and
# t-rvt.tpm is another file owned by the swtpm user. The keep case resets with keep_tpm and finds the object and the
# key. The cases run under config-templates.toml with agent_templates on and max_vms = 8.
unit_reset_vars_tpm() {
  local base=${WORK}/config-reset-vars-tpm.toml avail free
  avail=$(avail_mib)
  if ((avail < 2048)); then
    record reset-vars failed "needs 2048 MiB of available memory; the host has ${avail} MiB"
    return
  fi
  free=$(df --output=avail -BG -- "$(pool_path)" | tail -n 1 | tr -dc '0-9')
  if ((free < 10)); then
    record reset-vars failed "needs 10 GiB free in $(pool_path); it has ${free} GiB"
    return
  fi
  has_vol tpl@t-rvcap.meta && {
    record reset-vars failed "the template t-rvcap exists already"
    return
  }
  if ! sed -e 's/^snapshots = true$/&\nagent_templates = true/' -e 's/^max_vms = 3$/max_vms = 8/' \
    "${TESTBED}/config-templates.toml" > "${base}" \
    || ! grep -qxF 'agent_templates = true' "${base}" || ! grep -qxF 'max_vms = 8' "${base}"; then
    record reset-vars failed "could not write ${base}"
    return
  fi
  local tpm_reason=
  if ! tpm_gate_passes; then
    tpm_reason="the TPM gate fails on this host"
  elif ! curl -fsI --max-time 10 http://deb.debian.org/debian/ > /dev/null 2>&1; then
    tpm_reason="the host cannot reach deb.debian.org, so the guest cannot install tpm2-tools"
  fi
  run_case reset-vars-prepare "${base}"
  [[ -n ${tpm_reason} ]] || run_case reset-vars-tools "${base}"
  run_case reset-vars-capture "${base}"
  vsh pool-refresh "${POOL}" > /dev/null || record reset-vars-capture failed "could not refresh the pool"
  if has_vol tpl@t-rvcap.meta; then
    run_case reset-vars "${base}"
    if [[ -n ${tpm_reason} ]]; then
      local name
      for name in reset-vars-tpm reset-vars-tpm-reset reset-vars-tpm-keep reset-vars-tpm-delete; do
        record "${name}" skipped "${tpm_reason}"
      done
    else
      reset_vars_tpm "${base}"
    fi
  else
    record reset-vars failed "the capture made no template t-rvcap"
  fi
  run_case reset-vars-delete "${base}"
  delete_test_templates reset-vars "${base}" t-rvcap
}

# The cases of the TPM half of reset-vars-tpm, under config $1. They return early when a step they need failed; the
# caller cleans up.
reset_vars_tpm_cases() { # config
  local base=$1 log=${WORK}/logs uuid before after ek ek2 samples=0
  run_case reset-vars-tpm "${base}"
  ek=$(sed -n 's/^ek=\([0-9a-f]\{64\}\)$/\1/p' "${log}/reset-vars-tpm.out" | head -n 1)
  uuid=$(vsh domuuid t-rvt 2> /dev/null)
  if [[ -z ${ek} || -z ${uuid} ]]; then
    record reset-vars-tpm failed "no endorsement key hash in the log, or no UUID for t-rvt"
    return
  fi
  jq -n --arg ek "${ek}" '{ek: $ek}' > "${WORK}/vars.json" || {
    record reset-vars-tpm failed "could not write vars.json"
    return
  }
  vsh pool-refresh "${POOL}" > /dev/null || record reset-vars-tpm failed "could not refresh the pool"
  owned_by_swtpm t-rvt.tpm || record reset-vars-tpm failed "t-rvt.tpm is not owned by the swtpm user with mode 0600"
  before=$(vol_sha t-rvt.tpm)
  start_case reset-vars-tpm-reset "${base}" || return
  while kill -0 "${CASE_PID}" 2> /dev/null; do
    vsh list --all --name | grep -qxF t-rvt || record reset-vars-tpm-reset failed "t-rvt was not listed during the reset"
    [[ $(vsh domuuid t-rvt 2> /dev/null) == "${uuid}" ]] \
      || record reset-vars-tpm-reset failed "t-rvt had another UUID or none during the reset"
    ((samples++))
    sleep 0.2
  done
  finish_case reset-vars-tpm-reset
  echo "t-rvt was listed with its UUID in ${samples} samples during the reset"
  ((samples >= 5)) || record reset-vars-tpm-reset failed "only ${samples} samples of the list were taken during the reset"
  [[ $(vsh domuuid t-rvt) == "${uuid}" ]] || record reset-vars-tpm-reset failed "t-rvt has another UUID after the reset"
  vsh pool-refresh "${POOL}" > /dev/null || record reset-vars-tpm-reset failed "could not refresh the pool"
  owned_by_swtpm t-rvt.tpm || record reset-vars-tpm-reset failed "t-rvt.tpm is not owned by the swtpm user with mode 0600 after the reset"
  after=$(vol_sha t-rvt.tpm)
  [[ ${before} != "${after}" ]] || record reset-vars-tpm-reset failed "t-rvt.tpm holds the same state after the reset"
  ek2=$(sed -n 's/^ek=\([0-9a-f]\{64\}\)$/\1/p' "${log}/reset-vars-tpm-reset.out" | head -n 1)
  if [[ -z ${ek2} ]]; then
    record reset-vars-tpm-keep failed "no endorsement key hash in the log of the reset case"
    return
  fi
  jq -n --arg ek "${ek}" --arg ek2 "${ek2}" '{ek: $ek, ek2: $ek2}' > "${WORK}/vars.json"
  run_case reset-vars-tpm-keep "${base}"
  vsh pool-refresh "${POOL}" > /dev/null || record reset-vars-tpm-keep failed "could not refresh the pool"
  [[ $(vsh domuuid t-rvt) == "${uuid}" ]] || record reset-vars-tpm-keep failed "t-rvt has another UUID after the reset"
  owned_by_swtpm t-rvt.tpm || record reset-vars-tpm-keep failed "t-rvt.tpm is not owned by the swtpm user with mode 0600 after keep_tpm"
}

# The TPM half of reset-vars-tpm, under config $1: the cases, then one cleanup that every way out of them takes. It
# removes vars.json, and stops and deletes t-rvt when it exists, so that no volume of the VM remains.
reset_vars_tpm() { # config
  local left
  reset_vars_tpm_cases "$1"
  rm -f -- "${WORK:?}/vars.json"
  if vsh dominfo t-rvt > /dev/null 2>&1; then
    run_case reset-vars-tpm-delete "$1"
  else
    record reset-vars-tpm-delete skipped "t-rvt does not exist"
  fi
  vsh pool-refresh "${POOL}" > /dev/null || record reset-vars-tpm-delete failed "could not refresh the pool"
  vsh dominfo t-rvt > /dev/null 2>&1 && record reset-vars-tpm-delete failed "t-rvt is still defined"
  left=$(vols_named '^t-rvt')
  [[ -z ${left} ]] || record reset-vars-tpm-delete failed "volumes of t-rvt remain: ${left//$'\n'/ }"
}

unit_templates_expiry() {
  ensure_listed || record templates-expiry failed "could not define t-listed"
  run_case templates-expiry config-templates.toml
  if vols_named '^t-exp-' > /dev/null; then record templates-expiry failed "t-exp volumes remain"; fi
}

unit_templates_expiry_command() {
  local status
  run_case templates-expiry-command config-templates.toml
  wait_expired templates-expiry-command t-exp2 || {
    record templates-expiry-command failed "no expiry time"
    return
  }
  "${BIN}" --config "${TESTBED}/config-templates.toml" sweep > "${WORK}/logs/sweep.log" 2>&1
  status=$?
  ((status == 0)) || record templates-expiry-command failed "sweep exited ${status}, see ${WORK}/logs/sweep.log"
  if vsh dominfo t-exp2 > /dev/null 2>&1; then record templates-expiry-command failed "sweep kept t-exp2"; fi
  if vols_named '^t-exp2-' > /dev/null; then record templates-expiry-command failed "t-exp2 volumes remain"; fi
}

unit_templates_outside_disk() {
  local dir=${WORK}/outside file vm before owner
  file=${dir}/outside.img
  run_case templates-outside-disk-setup config-templates.toml
  if ! mkdir -p "${dir}" || ! truncate -s 1M "${file}"; then
    record templates-outside-disk failed "could not make ${file}"
    return
  fi
  before=$(sha256sum < "${file}")
  owner=$(stat -c %U "${file}")
  for vm in t-or t-oe; do
    vsh attach-disk "${vm}" "${file}" vdd --config --targetbus virtio --driver qemu --subdriver raw --mode readonly \
      > /dev/null || record templates-outside-disk failed "could not attach ${file} to ${vm}"
  done
  wait_expired templates-outside-disk-setup t-oe || record templates-outside-disk failed "no expiry time for t-oe"
  run_case templates-outside-disk config-templates.toml
  grep -q "expired VM 't-oe' .*outside.img is not a volume in manage.disk_pool" "${WORK}/logs/templates-outside-disk.err" \
    || record templates-outside-disk failed "the sweep did not log the outside disk as not deleted"
  [[ -f ${file} && $(sha256sum < "${file}") == "${before}" && $(stat -c %U "${file}") == "${owner}" ]] \
    || record templates-outside-disk failed "${file} changed"
  rm -f -- "${WORK:?}/outside/outside.img" && rmdir -- "${WORK:?}/outside"
}

# Another process, flock(1), holds the management lock for 40 s while the case runs. The server gets its own HOME, so
# its lock file is ${WORK}/home/.cache/virtmanager-mcp/manage.lock and servers of live sessions are not held up. The
# server's first create waits 30 s and fails; its second waits until the holder exits and succeeds.
unit_manage_lock() {
  local home=${WORK}/home holder
  if ! command -v flock > /dev/null; then
    record manage-lock skipped "flock is not installed"
    return
  fi
  if ! install -d -m 700 "${home}" "${home}/.cache" "${home}/.cache/virtmanager-mcp"; then
    record manage-lock failed "could not make ${home}"
    return
  fi
  flock -x "${home}/.cache/virtmanager-mcp/manage.lock" sleep 40 &
  holder=$!
  sleep 1
  HOME=${home} run_case manage-lock config-templates.toml
  wait "${holder}" || record manage-lock failed "the flock holder failed"
}

# config-templates.toml with every VM the server created capped at 768 MiB of memory together, so one 512 MiB VM
# runs and a second waits.
unit_memory_cap() {
  # A running owned VM from before the run counts toward the 768 MiB cap, so the case's sums would not hold.
  local vm running=()
  while read -r vm; do
    [[ -n ${vm} ]] && is_state "${vm}" running && running+=("${vm}")
  done <<< "${PRE_OWNED}"
  if ((${#running[@]} > 0)); then
    record memory-cap skipped "owned VMs from before the run are running and count toward the cap: ${running[*]}"
    return
  fi
  sed -e 's/^max_memory_mib = 1024$/&\nmax_total_memory_mib = 768/' "${TESTBED}/config-templates.toml" \
    > "${WORK}/config-memory-cap.toml" || {
    record memory-cap failed "could not write config-memory-cap.toml"
    return
  }
  grep -qx 'max_total_memory_mib = 768' "${WORK}/config-memory-cap.toml" || {
    record memory-cap failed "config-templates.toml has no max_memory_mib = 1024 line"
    return
  }
  run_case memory-cap "${WORK}/config-memory-cap.toml"
}

# Runs console-log with a pull directory of its own, then checks that the boot's log outlived delete_vm.
unit_console_log() {
  local pull=${WORK}/console-pull logs
  if ! rm -rf -- "${pull:?}" || ! mkdir -p -- "${pull}"; then
    record console-log failed "could not make ${pull}"
    return
  fi
  {
    printf 'host_pull_dirs = ["%s"]\n' "${pull}"
    cat "${TESTBED}/config-templates.toml"
  } > "${WORK}/config-console-log.toml" || {
    record console-log failed "could not write config-console-log.toml"
    return
  }
  run_case console-log "${WORK}/config-console-log.toml"
  shopt -s nullglob
  logs=("${pull}"/console/t-cl/*-g*.log)
  shopt -u nullglob
  if ((${#logs[@]} != 1)); then
    record console-log failed "expected one log in ${pull}/console/t-cl, found ${#logs[@]}"
  elif ! grep -qF "Booting \`Debian GNU/Linux'" "${logs[0]}"; then
    record console-log failed "${logs[0]} lacks the boot menu line"
  fi
}

unit_jobs() {
  rm -f -- "${WORK:?}/vars.json"
  run_case jobs config-templates.toml
  run_case jobs-reopen config-templates.toml
}

unit_owrt() { # case
  if ! vsh dominfo t-owrt > /dev/null 2>&1; then
    record "$1" skipped "no t-owrt"
  elif owrt_shut_off; then
    run_case "$1" config-templates.toml
  else
    record "$1" failed "could not shut t-owrt off"
  fi
}

# Builds $WORK/share, with a fixed tree to push, and the pull directory $WORK/pull, then writes the transfer configs:
# config-transfer.toml is config.toml with both directories, config-transfer-slow.toml lets a call wait 2 s, and
# config-transfer-caps.toml caps a pull at 64 KiB and 10 entries. The tree holds ignore rules in itself and in the
# share, ignored files, a script, a symlink inside and one leaving it, and a FIFO. Only the Windows cases push
# share/win-tree, whose names Windows cannot hold, beside ordinary ones. Does nothing the second time.
transfer_setup() {
  local share=${WORK}/share pull=${WORK}/pull tree=${WORK}/share/tree dirs name
  [[ -f ${WORK}/config-transfer.toml ]] && return 0
  mkdir -p -- "${tree}/sub" "${tree}/build" "${pull}" || return 1
  printf '*.tmp\nbuild/\n' > "${tree}/.gitignore" || return 1
  printf '*.secret\n' > "${share}/.gitignore"
  printf 'alpha\n' > "${tree}/a.txt"
  printf 'beta\n' > "${tree}/sub/b.txt"
  printf '#!/bin/sh\necho hi\n' > "${tree}/sub/run.sh"
  printf 'ignored\n' > "${tree}/skip.tmp"
  printf 'obj\n' > "${tree}/build/out.o"
  printf 'secret\n' > "${tree}/k.secret"
  printf 'outside\n' > "${share}/outside"
  printf 'windows transfer\n' > "${share}/win.txt"
  mkdir -p -- "${share}/win-tree/sub" "${share}/win-tree/aux" || return 1
  for name in CON nul.txt 'a?b' tail. Case.txt case.txt ok.txt sub/deep.txt été.txt aux/inner.txt; do
    printf '%s\n' "${name}" > "${share}/win-tree/${name}" || return 1
  done
  # Five levels of 50 characters: past Windows' 260-character limit once pushed to C:\Windows\Temp\vmm-deep.
  name=${share}/win-deep
  for _ in 1 2 3 4 5; do name+=/$(printf 'd%.0s' {1..50}); done
  mkdir -p -- "${name}" && printf 'deep\n' > "${name}/file.txt" || return 1
  mkdir -p -- "${share}/win-ete" && printf 'été\n' > "${share}/win-ete/été.txt" && printf 'a\n' > "${share}/win-ete/a.txt" \
    || return 1
  printf 'x\n' > "${pull}/a-file"
  # Fixed modes, whatever the umask, so the cases can expect them.
  find "${share}" "${pull}" -type f -exec chmod 644 {} + && find "${share}" "${pull}" -type d -exec chmod 755 {} + \
    && chmod 755 "${tree}/sub/run.sh" || return 1
  ln -s a.txt "${tree}/link-in" && ln -s ../outside "${tree}/link-out" && mkfifo "${tree}/pipe" \
    && ln -s ok.txt "${share}/win-tree/link-in" || return 1
  dirs=$(printf 'host_share_dirs = ["%s"]\nhost_pull_dirs = ["%s"]' "${share}" "${pull}")
  # Top-level keys go before the first table.
  { printf '%s\n' "${dirs}" && cat "${TESTBED}/config.toml"; } > "${WORK}/config-transfer.toml.new" || return 1
  { cat "${WORK}/config-transfer.toml.new" && printf '\n[limits]\nmax_wait_secs = 2\n'; } \
    > "${WORK}/config-transfer-slow.toml" || return 1
  { cat "${WORK}/config-transfer.toml.new" && printf '\n[limits]\nmax_pull_bytes = 65536\nmax_pull_entries = 10\n'; } \
    > "${WORK}/config-transfer-caps.toml" || return 1
  mv -- "${WORK}/config-transfer.toml.new" "${WORK}/config-transfer.toml"
}

# Writes the share, pull and tree paths into vars.json, where the transfer cases read them as ${share}, ${pull} and
# ${tree}; mcp_call.py fills saved values into call arguments only.
transfer_vars() {
  printf '{"share": "%s", "pull": "%s", "tree": "%s"}\n' "${WORK}/share" "${WORK}/pull" "${WORK}/share/tree" \
    > "${WORK}/vars.json"
}

# Fails case $1 unless every pulled entry is a file with mode 644 or a directory with mode 755, and the staging
# directory is empty.
check_pull_dir() {
  local pull=${WORK}/pull odd
  odd=$(find "${pull}" -mindepth 1 -path "${pull}/.vmm-staging" -prune -o \
    \( \( -type f ! -perm 644 \) -o \( -type d ! -perm 755 \) -o \( ! -type f ! -type d \) \) -print)
  [[ -z ${odd} ]] || record "$1" failed "pulled entries with another mode or type: ${odd//$'\n'/ }"
  [[ -z $(ls -A -- "${pull}/.vmm-staging" 2> /dev/null) ]] || record "$1" failed "${pull}/.vmm-staging is not empty"
}

# Fails case $1 unless the pulled file $2, relative to the pull directory, holds exactly $3.
check_pulled() {
  cmp -s <(printf '%s' "$3") "${WORK}/pull/$2" || record "$1" failed "pull/$2 does not hold what the guest wrote"
}

# Fails case $1 when the work directory, which is on tmpfs here, holds a file over 1 MiB.
check_work_small() {
  local big
  big=$(find "${WORK}" -type f -size +1M -print)
  [[ -z ${big} ]] || record "$1" failed "large files left in ${WORK}: ${big//$'\n'/ }"
}

unit_transfer() { # case
  local config=${WORK}/config-transfer.toml big
  if ! transfer_setup; then
    record "$1" failed "could not build ${WORK}/share and the transfer configs"
    return
  fi
  if ! trial_ready; then
    record "$1" failed "trial-deb13 agent does not answer"
    return
  fi
  transfer_vars
  case $1 in
    transfer-file)
      run_case "$1" "${config}"
      check_pulled "$1" file/f.txt $'guest-file\n'
      ;;
    transfer-pull)
      run_case "$1" "${config}"
      # The last pull replaced the tree with the guest's sub directory, so only its file is left.
      check_pulled "$1" tree/b.txt $'beta\n'
      [[ ! -e ${WORK}/pull/tree/a.txt ]] || record "$1" failed "overwrite left pull/tree/a.txt behind"
      run_case transfer-pull-caps "${WORK}/config-transfer-caps.toml"
      [[ -z $(find "${WORK}/pull" -maxdepth 1 -name 'caps-*' -print) ]] \
        || record transfer-pull-caps failed "a refused pull left pull/caps-* behind"
      check_pull_dir transfer-pull-caps
      ;;
    transfer-background)
      big=${WORK}/share/big
      mkdir -p -- "${big}" && chmod 755 "${big}"
      # yes ends on SIGPIPE, so the file's size is the check.
      yes "${BIG_PATTERN}" | head -c "${BIG_BYTES}" > "${big}/big.bin"
      if [[ $(stat -c %s "${big}/big.bin") != "${BIG_BYTES}" ]]; then
        record "$1" failed "could not write ${big}/big.bin"
      else
        chmod 644 "${big}/big.bin"
        run_case "$1" "${WORK}/config-transfer-slow.toml"
        [[ $(sha256sum < "${WORK}/pull/bg/big.bin" 2> /dev/null) == "${BIG_SHA256}  -" ]] \
          || record "$1" failed "pull/bg/big.bin does not match the guest's file"
      fi
      check_pull_dir "$1"
      rm -rf -- "${big:?}" "${WORK:?}/pull/bg"
      check_work_small "$1"
      # The stop during a push leaves .vmm-* entries beside its target; the follow-up case deletes them.
      if trial_ready; then
        transfer_vars
        run_case transfer-background-after "${config}"
      else
        record transfer-background-after failed "trial-deb13 did not start again"
      fi
      ;;
    *) run_case "$1" "${config}" ;;
  esac
  check_pull_dir "$1"
}

# Writes $WORK/config-screen.toml: config-templates.toml with t-inst, t-win and t-win11 allowed and powered, and the
# OCR models.
write_screen_config() {
  local file=${WORK}/config-screen.toml dir=${OCR_MODELS//\\/\\\\} vms='"t-inst", "t-win", "t-win11", '
  dir=${dir//\"/\\\"}
  sed -e "s/^allowed_vms = \[/allowed_vms = [${vms}/" -e "s/^power_vms = \[/power_vms = [${vms}/" \
    "${TESTBED}/config-templates.toml" > "${file}" || return 1
  [[ $(grep -cF -e "allowed_vms = [${vms}" -e "power_vms = [${vms}" "${file}") == 2 ]] || return 1
  printf '\n[display]\nocr_models = "%s"\n' "${dir}" >> "${file}"
}

# Writes $WORK/config-windows.toml: config-templates.toml with t-win11 allowed and powered, and the transfer
# directories that transfer_setup built; and config-windows-caps.toml, which also caps a pull at 64 MiB.
write_windows_config() {
  local file=${WORK}/config-windows.toml
  {
    printf 'host_share_dirs = ["%s"]\nhost_pull_dirs = ["%s"]\n' "${WORK}/share" "${WORK}/pull"
    sed -e 's/^allowed_vms = \[/allowed_vms = ["t-win11", /' -e 's/^power_vms = \[/power_vms = ["t-win11", /' \
      "${TESTBED}/config-templates.toml"
  } > "${file}" || return 1
  [[ $(grep -cF -e 'allowed_vms = ["t-win11", ' -e 'power_vms = ["t-win11", ' "${file}") == 2 ]] || return 1
  { cat "${file}" && printf '\n[limits]\nmax_pull_bytes = 67108864\n'; } > "${WORK}/config-windows-caps.toml"
}

# Prints why the Windows cases cannot run, or nothing when they can. A running t-win11 already holds its memory.
win_blocker() {
  local avail
  if ! vsh dominfo t-win11 > /dev/null 2>&1; then
    echo "no t-win11; tests/testbed/win11/build.sh makes it"
    return
  fi
  is_state t-win11 running && return
  avail=$(avail_mib)
  ((avail >= WIN_VM_MIB)) || echo "t-win11 needs ${WIN_VM_MIB} MiB of available memory; the host has ${avail} MiB"
}

win_ready() { # [vm]
  local vm=${1:-t-win11}
  is_state "${vm}" running || vsh start "${vm}" > /dev/null || return 1
  wait_until 600 agent_answers "${vm}"
}

# Shuts t-win11 down through its agent, which Windows obeys while a user is logged on, unlike the ACPI button; powers
# it off if that fails.
win_shut_off() { # [vm]
  local vm=${1:-t-win11}
  is_state "${vm}" "shut off" && return 0
  vsh shutdown "${vm}" --mode agent > /dev/null 2>&1 || vsh shutdown "${vm}" > /dev/null 2>&1
  wait_until 180 is_state "${vm}" "shut off" && return 0
  vsh destroy "${vm}" > /dev/null && wait_until 30 is_state "${vm}" "shut off"
}

# The blank disk that win-push-volume attaches to t-win11 as a second volume.
readonly WIN_EXTRA_VOL=t-push-vol.qcow2
readonly WIN_EXTRA_DEV=sde

# Shuts t-win11 off, then detaches and deletes WIN_EXTRA_VOL wherever it is still attached or present.
win_detach_volume() {
  local status=0
  win_shut_off || return 1
  if vsh dumpxml --inactive t-win11 | grep -qF -- "${WIN_EXTRA_VOL}"; then
    vsh detach-disk t-win11 "${WIN_EXTRA_DEV}" --config > /dev/null || status=1
  fi
  if vsh vol-info --pool "${POOL}" "${WIN_EXTRA_VOL}" > /dev/null 2>&1; then
    vsh vol-delete --pool "${POOL}" "${WIN_EXTRA_VOL}" > /dev/null || status=1
  fi
  return "${status}"
}

# Runs win-push-volume under config $1, with a blank 1 GiB disk attached to t-win11, then removes the disk.
win_push_volume() {
  local config=$1 path reason=
  if ! win_shut_off; then
    reason="could not shut t-win11 off"
  elif ! vsh vol-create-as "${POOL}" "${WIN_EXTRA_VOL}" 1G --format qcow2 > /dev/null; then
    reason="could not create ${WIN_EXTRA_VOL}"
  elif ! path=$(vsh vol-path --pool "${POOL}" "${WIN_EXTRA_VOL}") \
    || ! vsh attach-disk t-win11 "${path}" "${WIN_EXTRA_DEV}" --targetbus sata --driver qemu --subdriver qcow2 \
      --config > /dev/null; then
    reason="could not attach ${WIN_EXTRA_VOL} to t-win11"
  elif ! win_ready; then
    reason="the t-win11 agent did not answer"
  fi
  if [[ -n ${reason} ]]; then
    record win-push-volume failed "${reason}"
  else
    run_case win-push-volume "${config}"
  fi
  win_detach_volume || record win-push-volume failed "could not detach and delete ${WIN_EXTRA_VOL}"
}

# win-exec starts t-win11 and shuts it down; the job and wait cases then run on a fresh start, sharing vars.json, and
# the transfer cases last, with vars.json rewritten for the transfer directories and the caps case under its own
# config. win-push-volume runs after a restart with a second disk attached.
unit_windows() {
  local cases=(win-exec win-jobs win-jobs-reopen win-jobs-refusals win-wait win-transfer win-transfer-caps
    win-push-place win-push-volume)
  local config=${WORK}/config-windows.toml reason case
  reason=$(win_blocker)
  if [[ -n ${reason} ]]; then
    for case in "${cases[@]}"; do record "${case}" skipped "${reason}"; done
    return
  fi
  if ! transfer_setup; then
    reason="could not build ${WORK}/share and the transfer configs"
  elif ! write_windows_config; then
    reason="could not write ${config}"
  elif ! win_shut_off; then
    reason="could not shut t-win11 off"
  fi
  if [[ -n ${reason} ]]; then
    for case in "${cases[@]}"; do record "${case}" failed "${reason}"; done
    return
  fi
  run_case win-exec "${config}"
  rm -f -- "${WORK:?}/vars.json"
  if win_ready; then
    for case in "${cases[@]:1}"; do
      [[ ${case} == win-push-volume ]] && continue
      [[ ${case} == win-transfer ]] && transfer_vars
      if [[ ${case} == win-transfer-caps ]]; then
        run_case "${case}" "${WORK}/config-windows-caps.toml"
      else
        run_case "${case}" "${config}"
      fi
    done
    check_pulled win-transfer win/vmm-win.txt $'windows transfer\n'
    check_pulled win-transfer win-dir/a.txt $'alpha\n'
    check_pulled win-transfer win-dir/sub/b.txt $'beta\n'
    check_pulled win-transfer win-ete/a.txt $'a\n'
    check_pulled win-transfer win-ete/été.txt $'été\n'
    [[ ! -e ${WORK}/pull/win-jp ]] || record win-transfer failed "the refused pull of vmm-jp left pull/win-jp behind"
    check_pull_dir win-transfer
    [[ -z $(find "${WORK}/pull" -maxdepth 1 \( -name win-big -o -name win-loop \) -print) ]] \
      || record win-transfer-caps failed "a refused Windows pull left pull/win-big or pull/win-loop behind"
    check_pull_dir win-transfer-caps
    win_push_volume "${config}"
  else
    for case in "${cases[@]:1}"; do record "${case}" failed "the t-win11 agent did not answer"; done
  fi
  win_shut_off || record win-wait failed "could not shut t-win11 off"
}

unit_win_screen() {
  local reason
  if [[ -z ${OCR_MODELS} ]]; then
    record win-screen skipped "${NO_OCR_MODELS}"
    return
  fi
  reason=$(win_blocker)
  if [[ -n ${reason} ]]; then
    record win-screen skipped "${reason}"
    return
  fi
  if [[ ! -f ${WORK}/config-screen.toml ]]; then
    record win-screen failed "could not write ${WORK}/config-screen.toml"
  elif ! win_ready; then
    record win-screen failed "the t-win11 agent did not answer"
  else
    run_case win-screen "${WORK}/config-screen.toml"
  fi
  win_shut_off || record win-screen failed "could not shut t-win11 off"
}

# Prints why win-network cannot run, or nothing when it can. A running t-win11net already holds its memory.
win_net_blocker() {
  local avail tool
  for tool in ssh ssh-keygen jq; do
    command -v "${tool}" > /dev/null || {
      echo "${tool} is not installed"
      return
    }
  done
  if ! vsh dominfo t-win11net > /dev/null 2>&1; then
    echo "no t-win11net; tests/testbed/guests.md says how create_vm makes it"
    return
  fi
  is_state t-win11net running && return
  avail=$(avail_mib)
  ((avail >= WIN_NET_VM_MIB)) \
    || echo "t-win11net needs ${WIN_NET_VM_MIB} MiB of available memory; the host has ${avail} MiB"
}

# Whether t-win11net has a lease and its SSH port accepts a connection, which means that Windows has finished booting
# far enough for the guest agent to answer commands in time.
win_net_ssh_open() {
  local ip
  ip=$(vsh domifaddr t-win11net --source lease 2> /dev/null | awk '/ipv4/ { split($4, a, "/"); print a[1]; exit }')
  # shellcheck disable=SC2016 # $0 is the subshell's own argument.
  [[ -n ${ip} ]] && timeout 3 bash -c 'echo > "/dev/tcp/$0/22"' "${ip}" 2> /dev/null
}

# This unit starts t-win11net and waits for its SSH server. win-network then checks the address in vm_addresses and
# installs a test key for the SSH server; the unit logs in from the host with that key, at the address the case's
# vm_addresses call returned, and shuts the VM off.
unit_win_network() {
  local config=${WORK}/config-win-network.toml key=${WORK}/win-network-key reason ip out
  reason=$(win_net_blocker)
  if [[ -n ${reason} ]]; then
    record win-network skipped "${reason}"
    return
  fi
  rm -f -- "${key}" "${key}.pub"
  sed -e 's/^allowed_vms = \[/allowed_vms = ["t-win11net", /' -e 's/^power_vms = \[/power_vms = ["t-win11net", /' \
    "${TESTBED}/config-templates.toml" > "${config}" \
    && [[ $(grep -cF -e 'allowed_vms = ["t-win11net", ' -e 'power_vms = ["t-win11net", ' "${config}") == 2 ]] \
    || reason="could not write ${config}"
  if [[ -z ${reason} ]]; then
    ssh-keygen -q -t ed25519 -N '' -C vmm-testbed -f "${key}" > /dev/null || reason="could not make a test key"
  fi
  if [[ -z ${reason} ]]; then
    jq -n --rawfile pub "${key}.pub" '{pubkey: ($pub | rtrimstr("\n"))}' > "${WORK}/vars.json" \
      || reason="could not write ${WORK}/vars.json"
  fi
  if [[ -z ${reason} ]]; then
    win_ready t-win11net || reason="the t-win11net agent did not answer"
  fi
  if [[ -z ${reason} ]] && ! wait_until 300 win_net_ssh_open; then
    reason="the t-win11net SSH port did not open within 300 s"
  fi
  if [[ -n ${reason} ]]; then
    record win-network failed "${reason}"
    win_shut_off t-win11net || record win-network failed "could not shut t-win11net off"
    return
  fi
  run_case win-network "${config}"
  ip=$(sed -n '/^### vm_addresses/{n;p;q}' "${WORK}/logs/win-network.out" \
    | jq -r '[.interfaces[] | select(.source == "lease") | .addresses[].address][0] // empty' 2> /dev/null)
  if [[ ! ${ip} =~ ^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    record win-network failed "no lease address in the vm_addresses reply"
  else
    out=$(ssh -i "${key}" -o BatchMode=yes -o IdentitiesOnly=yes -o StrictHostKeyChecking=no \
      -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR -o ConnectTimeout=20 "tester@${ip}" whoami 2>&1)
    [[ ${out//$'\r'/} == 't-win11net\tester' ]] \
      || record win-network failed "ssh to tester@${ip} with the test key printed: ${out}"
  fi
  rm -f -- "${key}" "${key}.pub" "${WORK:?}/vars.json"
  win_shut_off t-win11net || record win-network failed "could not shut t-win11net off"
}

# Whether TCP port $2 at $1 accepts a connection from the host.
tcp_open() { # ip port
  # shellcheck disable=SC2016 # $0 and $1 are the subshell's own arguments.
  timeout 5 bash -c 'exec 3<> "/dev/tcp/$0/$1"' "$1" "$2" 2> /dev/null
}

# win-rdp runs on t-win11net, as win-network does, and is a unit of its own so that it runs alone:
# `run-all.sh win-rdp`. It is in the default run, like win-network, because the Windows cases have no opt-in switch;
# a host without the VM or 9 GiB of memory skips it. The case expects the state of a fresh Windows 11 guest, with
# Remote Desktop off, enables it through `exec`, and the unit then connects to port 3389 at the address vm_addresses
# reported. win-rdp-after turns Remote Desktop off again, runs even when win-rdp failed, and the unit expects the
# port closed before it shuts the VM off.
unit_win_rdp() {
  local config=${WORK}/config-win-rdp.toml reason ip
  reason=$(win_net_blocker)
  if [[ -n ${reason} ]]; then
    record win-rdp skipped "${reason}"
    return
  fi
  sed -e 's/^allowed_vms = \[/allowed_vms = ["t-win11net", /' -e 's/^power_vms = \[/power_vms = ["t-win11net", /' \
    "${TESTBED}/config-templates.toml" > "${config}" \
    && [[ $(grep -cF -e 'allowed_vms = ["t-win11net", ' -e 'power_vms = ["t-win11net", ' "${config}") == 2 ]] \
    || reason="could not write ${config}"
  if [[ -z ${reason} ]]; then
    win_ready t-win11net || reason="the t-win11net agent did not answer"
  fi
  if [[ -z ${reason} ]] && ! wait_until 300 win_net_ssh_open; then
    reason="the t-win11net SSH port did not open within 300 s"
  fi
  if [[ -n ${reason} ]]; then
    record win-rdp failed "${reason}"
    win_shut_off t-win11net || record win-rdp failed "could not shut t-win11net off"
    return
  fi
  RDP_CONFIG=${config} RDP_ENABLED=1
  run_case win-rdp "${config}"
  ip=$(sed -n '/^### vm_addresses/{n;p;q}' "${WORK}/logs/win-rdp.out" \
    | jq -r '[.interfaces[] | select(.source == "lease") | .addresses[].address][0] // empty' 2> /dev/null)
  if [[ ! ${ip} =~ ^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    record win-rdp failed "no lease address in the vm_addresses reply"
  else
    tcp_open "${ip}" 3389 || record win-rdp failed "${ip} port 3389 did not accept a connection after RDP was enabled"
  fi
  run_case win-rdp-after "${config}"
  RDP_ENABLED=
  if [[ ${ip} =~ ^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+$ ]] && tcp_open "${ip}" 3389; then
    record win-rdp-after failed "${ip} port 3389 still accepts connections after RDP was disabled"
  fi
  win_shut_off t-win11net || record win-rdp-after failed "could not shut t-win11net off"
}

# Writes $WORK/config-<name>.toml: config-templates.toml with one more line after the line that matches $2.
write_variant() { # name after-line line
  local file=${WORK}/config-$1.toml
  sed -e "/^$2\$/a $3" "${TESTBED}/config-templates.toml" > "${file}" || return 1
  grep -qxF -- "$3" "${file}"
}

# The crash under on_crash = "destroy": libvirt stops the VM, and the next start moves the panic to the previous run.
unit_diag_crash_destroy() {
  if write_variant crash-destroy '\[manage\]' 'on_crash = "destroy"'; then
    run_case diag-crash-destroy "${WORK}/config-crash-destroy.toml"
  else
    record diag-crash-destroy failed "could not write ${WORK}/config-crash-destroy.toml"
  fi
}

# diag-stats leaves t-dst running for the read-only server, and diag-stats-after deletes it.
unit_diag_stats() {
  run_case diag-stats config-templates.toml
  if sed -e 's/^read_only = false$/read_only = true/' "${TESTBED}/config-templates.toml" > "${WORK}/config-read-only.toml" \
    && grep -qxF 'read_only = true' "${WORK}/config-read-only.toml"; then
    run_case diag-stats-read-only "${WORK}/config-read-only.toml"
  else
    record diag-stats-read-only failed "could not write ${WORK}/config-read-only.toml"
  fi
  run_case diag-stats-after config-templates.toml
}

# The template tools are advertised under config-agent-templates.toml, which has no template, and under
# config-templates.toml, which has some. Only the first lists no template. Both run with tpl@t-broken.meta in the pool,
# a 64 KiB volume of x bytes that no record parses from: the first case finds it under incomplete, and the second, with
# agent_templates off, ignores it. The volume is made with virsh vol-create-as and vol-upload, and deleted afterwards.
unit_agent_templates_gating() {
  local junk=${WORK}/t-broken.meta
  if has_vol tpl@t-broken.meta; then
    record agent-templates-gating failed "tpl@t-broken.meta already exists; delete it first"
    return
  fi
  head -c 65536 /dev/zero | tr '\0' x > "${junk}"
  if ! vsh vol-create-as "${POOL}" tpl@t-broken.meta 65536 --format raw > /dev/null \
    || ! vsh vol-upload --pool "${POOL}" tpl@t-broken.meta "${junk}" > /dev/null; then
    record agent-templates-gating failed "could not make tpl@t-broken.meta"
    return
  fi
  run_case agent-templates-gating config-agent-templates.toml
  run_case agent-templates-gating-config config-templates.toml
  vsh vol-delete --pool "${POOL}" tpl@t-broken.meta > /dev/null || record agent-templates-gating failed "could not delete tpl@t-broken.meta"
}

# The directory the image cases read host images from, in the repository on the disk filesystem, not on tmpfs, which
# uses RAM. The large images stay between runs, and .scratch/ is not tracked.
readonly SHARE=${REPO}/.scratch/testbed-share
readonly MIB=1048576

# Builds the images the image cases use in ${SHARE}. debian13.qcow2 is a download of the template volume, which the
# pool file's owner keeps the account from reading, and debian13.img is its raw conversion, which skips zero blocks.
# sparse.img is a 4 GiB raw file with 1040 MiB of random data at its start and 1 MiB at 3 GiB. random3g.img is 3 GiB of
# random data, which takes a template import long enough to outlast a one-second call. The large images stay
# when they exist; the small refusal images, cluster2m.qcow2 and cluster4k.qcow2 are made again each run.
# cluster2m.qcow2 is a 1 GiB qcow2 with 2 MiB clusters, whose first mebibyte past the header is zeros.
# cluster4k.qcow2 is an 8 MiB qcow2 with 4 KiB clusters whose first MiB of the disk is written zeros, which sit in the
# file from 20 KiB to 1 MiB. A fresh libvirt qcow2 volume keeps a few bytes of its own metadata at 64 KiB and 128 KiB,
# and a hole leaves them there, so a hole sent over those zeros would show up as data in the guest's disk. Only a start
# sent as data copies the image faithfully.
build_share_images() {
  mkdir -p -- "${SHARE}" || return 1
  if [[ ! -s ${SHARE}/debian13.qcow2 || ! -s ${SHARE}/debian13.img ]]; then
    rm -f -- "${SHARE:?}/debian13.qcow2" "${SHARE:?}/debian13.img" "${SHARE:?}/debian13.part"
    vsh vol-download --pool "${POOL}" "${TEMPLATE}" "${SHARE}/debian13.part" \
      && qemu-img convert -O raw "${SHARE}/debian13.part" "${SHARE}/debian13.img" \
      && mv -- "${SHARE}/debian13.part" "${SHARE}/debian13.qcow2" || return 1
  fi
  if [[ ! -s ${SHARE}/sparse.img ]]; then
    rm -f -- "${SHARE:?}/sparse.part"
    truncate -s 4G "${SHARE}/sparse.part" \
      && dd if=/dev/urandom of="${SHARE}/sparse.part" bs=1M count=1040 conv=notrunc status=none \
      && dd if=/dev/urandom of="${SHARE}/sparse.part" bs=1M count=1 seek=3072 conv=notrunc status=none \
      && mv -- "${SHARE}/sparse.part" "${SHARE}/sparse.img" || return 1
  fi
  if [[ ! -s ${SHARE}/random3g.img ]]; then
    rm -f -- "${SHARE:?}/random3g.part"
    dd if=/dev/urandom of="${SHARE}/random3g.part" bs=1M count=3072 status=none \
      && mv -- "${SHARE}/random3g.part" "${SHARE}/random3g.img" || return 1
  fi
  local small
  for small in backing.qcow2 datafile.qcow2 datafile.bin encrypted.qcow2 tiny.qcow2 big-virtual.qcow2 link-outside.img \
    cluster2m.qcow2 cluster4k.qcow2; do
    rm -f -- "${SHARE:?}/${small}"
  done
  qemu-img create -q -f qcow2 -b debian13.qcow2 -F qcow2 "${SHARE}/backing.qcow2" \
    && qemu-img create -q -f qcow2 -o data_file="${SHARE}/datafile.bin" "${SHARE}/datafile.qcow2" 1G \
    && qemu-img create -q -f qcow2 --object secret,id=sec0,data=testbed -o encrypt.format=luks,encrypt.key-secret=sec0 \
      "${SHARE}/encrypted.qcow2" 1G \
    && qemu-img create -q -f qcow2 "${SHARE}/tiny.qcow2" 1G \
    && qemu-img create -q -f qcow2 "${SHARE}/big-virtual.qcow2" 11G \
    && qemu-img create -q -f qcow2 -o cluster_size=2M "${SHARE}/cluster2m.qcow2" 1G \
    && qemu-io -f qcow2 -c 'write -P 0x5a 8M 4M' -c 'write -P 0xa5 700M 2M' "${SHARE}/cluster2m.qcow2" > /dev/null \
    && qemu-img create -q -f qcow2 -o cluster_size=4096 "${SHARE}/cluster4k.qcow2" 8M \
    && qemu-io -f qcow2 -c 'write -P 0 0 1M' -c 'write -P 0x5a 6M 1M' "${SHARE}/cluster4k.qcow2" > /dev/null \
    && ln -s /etc/hostname "${SHARE}/link-outside.img"
}

# The names of the volumes in the pool, sorted, one per line.
pool_volumes() { vsh vol-list "${POOL}" | awk '{ print $1 }' | sort; }

# Reads the Capacity or Allocation of volume $2 in bytes, given the field name $1.
vol_bytes() { vsh vol-info --bytes --pool "${POOL}" "$2" | awk -v field="$1:" '$1 == field { print $2 }'; }

# Whether the $3 bytes at offset $2 of volume $1 equal the bytes of file $4 from its offset $5. The volume is read with
# virsh vol-download, since the pool file is not readable by this account.
vol_part_equals() { # volume offset length file file_offset
  local part=${WORK}/vol.part status
  vsh vol-download --pool "${POOL}" "$1" "${part}" --offset "$2" --length "$3" > /dev/null || return 1
  cmp -s -n "$3" -i "0:$5" "${part}" "$4"
  status=$?
  rm -f -- "${part}"
  return "${status}"
}

# After create_vm made t-idsp.img from sparse.img: libvirt shows the raw volume as sparse as its source, 4 GiB in
# capacity and about 1 GiB allocated, and the data and the holes read back as the file holds them.
check_sparse_import() {
  local vol=t-idsp.img capacity allocation
  capacity=$(vol_bytes Capacity "${vol}")
  allocation=$(vol_bytes Allocation "${vol}")
  if [[ -z ${capacity} || -z ${allocation} ]]; then
    record image-disk-sparse failed "no volume ${vol}"
    return
  fi
  echo "sparse check: ${vol} Capacity ${capacity} B, Allocation ${allocation} B" | tee -a "${WORK}/logs/image-disk-sparse.out"
  ((capacity == 4096 * MIB)) || record image-disk-sparse failed "capacity ${capacity} is not 4 GiB"
  ((allocation >= 1041 * MIB && allocation <= 1100 * MIB)) \
    || record image-disk-sparse failed "allocation ${allocation} is not about 1 GiB"
  vol_part_equals "${vol}" 0 $((1040 * MIB)) "${SHARE}/sparse.img" 0 \
    || record image-disk-sparse failed "the data at the start differs from the source"
  vol_part_equals "${vol}" $((3072 * MIB)) "${MIB}" "${SHARE}/sparse.img" $((3072 * MIB)) \
    || record image-disk-sparse failed "the data at 3 GiB differs from the source"
  vol_part_equals "${vol}" $((2048 * MIB)) "${MIB}" /dev/zero 0 \
    || record image-disk-sparse failed "the hole at 2 GiB does not read as zeros"
  vol_part_equals "${vol}" $((4095 * MIB)) "${MIB}" /dev/zero 0 \
    || record image-disk-sparse failed "the trailing hole does not read as zeros"
}

# After create_vm made volume $1 from the qcow2 file $2 in ${SHARE}: the capacity is the image's virtual size, and the
# volume holds the same disk as the source, which qemu-img compare reads as the guest would.
check_qcow2_import() { # volume source
  local vol=$1 source=${SHARE}/$2 copy=${WORK}/import-check.qcow2 capacity virtual
  capacity=$(vol_bytes Capacity "${vol}")
  if [[ -z ${capacity} ]]; then
    record image-disk-sparse failed "no volume ${vol}"
    return
  fi
  virtual=$(qemu-img info --output=json "${source}" | jq -r '."virtual-size"')
  echo "qcow2 check: ${vol} Capacity ${capacity} B, source virtual size ${virtual} B" | tee -a "${WORK}/logs/image-disk-sparse.out"
  [[ ${capacity} == "${virtual}" ]] || record image-disk-sparse failed "capacity ${capacity} is not the virtual size ${virtual} of $2"
  if vsh vol-download --pool "${POOL}" "${vol}" "${copy}" > /dev/null; then
    qemu-img check "${copy}" > /dev/null 2>&1 || record image-disk-sparse failed "qemu-img check finds ${vol} damaged"
    qemu-img compare -f qcow2 -F qcow2 "${source}" "${copy}" > /dev/null \
      || record image-disk-sparse failed "${vol} differs from its source $2"
  else
    record image-disk-sparse failed "could not download ${vol}"
  fi
  rm -f -- "${copy}"
}

# image-disk makes VMs with create_vm disk_image from the images build_share_images writes, under
# config-agent-templates.toml with host_share_dirs set to ${SHARE} and max_vms 4. The refusals and the cap, which is 1 GiB in the
# second config, leave no volume in the pool. The boots follow, then the sparse raw import and the three qcow2 imports,
# which this unit checks against their sources before image-disk-after boots the Debian qcow2 VM and deletes all four.
# Afterwards the pool lists what it listed before.
unit_image_disk() {
  local config=${WORK}/config-image-disk.toml cap_config=${WORK}/config-image-disk-cap.toml avail before after
  avail=$(avail_mib)
  if ((avail < 2048)); then
    record image-disk failed "needs 2048 MiB of available memory; the host has ${avail} MiB"
    return
  fi
  if ! build_share_images; then
    record image-disk failed "could not build the images in ${SHARE}"
    return
  fi
  if ! sed -e "s|^host_share_dirs = \\[\\]\$|host_share_dirs = [\"${SHARE}\"]|" -e 's/^max_vms = 3$/max_vms = 4/' \
    "${TESTBED}/config-agent-templates.toml" > "${config}" \
    || ! grep -qxF "host_share_dirs = [\"${SHARE}\"]" "${config}" || ! grep -qxF 'max_vms = 4' "${config}"; then
    record image-disk failed "could not write ${config}"
    return
  fi
  { cat -- "${config}" && printf '\n[limits]\nmax_disk_image_gib = 1\n'; } > "${cap_config}"
  printf '{"share": "%s"}\n' "${SHARE}" > "${WORK}/vars.json"
  before=$(pool_volumes)
  run_case image-disk-refusals "${config}"
  run_case image-disk-cap "${cap_config}"
  after=$(pool_volumes)
  [[ ${before} == "${after}" ]] || record image-disk-cap failed "a refused create left a volume in ${POOL}"
  run_case image-disk "${config}"
  run_case image-disk-sparse "${config}"
  check_sparse_import
  check_qcow2_import t-idq.qcow2 debian13.qcow2
  check_qcow2_import t-idc2.qcow2 cluster2m.qcow2
  check_qcow2_import t-idc3.qcow2 cluster4k.qcow2
  run_case image-disk-after "${config}"
  # delete_vm removes the TPM state file without libvirt, so the pool lists it until it is rescanned.
  vsh pool-refresh "${POOL}" > /dev/null || record image-disk-after failed "could not refresh the pool"
  after=$(pool_volumes)
  [[ ${before} == "${after}" ]] \
    || record image-disk-after failed "the pool lists other volumes than before the cases: $(diff <(echo "${before}") <(echo "${after}") | tr '\n' ' ')"
  rm -f -- "${WORK:?}/vars.json"
}

# Deletes the test templates $3..., which are named t-*, with template_delete through a server that runs under config
# $2, and then checks that none of their four volumes `tpl@<name>.<ext>` is left. A template whose record is gone is
# left to the cleanup at the end of the run, which removes tpl@t-* volumes, and the check names it.
delete_test_templates() { # case config name...
  local label=$1 config=$2 file=${WORK}/delete-templates.json name ext left=() names=()
  shift 2
  for name in "$@"; do
    [[ ${name} == t-* ]] || continue
    has_vol "tpl@${name}.meta" && names+=("${name}")
  done
  if ((${#names[@]} > 0)); then
    jq -n '[$ARGS.positional[] | {tool: "template_delete", args: {name: .}}]' --args "${names[@]}" > "${file}" \
      || record "${label}" failed "could not write ${file}"
    python3 -I "${TESTBED}/mcp_call.py" "${file}" -- "${BIN}" --config "${config}" \
      >> "${WORK}/logs/delete-templates.out" 2>&1 || record "${label}" failed "template_delete helper failed, see ${WORK}/logs/delete-templates.out"
  fi
  vsh pool-refresh "${POOL}" > /dev/null || record "${label}" failed "could not refresh the pool"
  for name in "$@"; do
    [[ ${name} == t-* ]] || continue
    for ext in qcow2 img vars meta; do
      has_vol "tpl@${name}.${ext}" && left+=("tpl@${name}.${ext}")
    done
  done
  ((${#left[@]} == 0)) || record "${label}" failed "template_delete left ${left[*]}"
}

# template-import imports images from ${SHARE} with template_create, under config-agent-templates.toml with
# host_share_dirs set to ${SHARE}. The refusals leave no volume in the pool. The caps case runs with max_templates and
# max_template_gib at 1. The main case runs with max_wait_secs and max_transfers at 1, so that the import of random3g.img
# replies with a transfer, which a lone transfer_done waits for and a second import finds no slot beside. The VM case
# imports debian13.img within one call and makes a BIOS and a UEFI VM from it. With the TPM gate passing, a second import
# of debian13.img records UEFI in setup mode and a TPM, and its VM shows SetupMode 1 and /dev/tpmrm0 in the guest
# (template-import-uefi-tpm). The expiry case imports tiny.qcow2 and makes a VM from it with lifetime_minutes 1 and no
# start, which the server's own sweep must delete within 130 s, and then deletes the template. It runs once the unit has
# deleted the templates of the cases before it, which count toward max_templates. The unit deletes the templates with
# template_delete afterwards, and the pool lists what it listed before. The last case ends the client's input during an
# import (check_import_eof). Waits for a copy to end repeat the call (the case files' "retry"), so no case depends on how
# fast the host copies.
unit_template_import() {
  local base=${WORK}/config-template-import.toml caps=${WORK}/config-template-import-caps.toml
  local slow=${WORK}/config-template-import-slow.toml avail before after
  avail=$(avail_mib)
  if ((avail < 2048)); then
    record template-import failed "needs 2048 MiB of available memory; the host has ${avail} MiB"
    return
  fi
  if ! build_share_images; then
    record template-import failed "could not build the images in ${SHARE}"
    return
  fi
  if ! sed -e "s|^host_share_dirs = \\[\\]\$|host_share_dirs = [\"${SHARE}\"]|" -e 's/^max_vms = 3$/max_vms = 4/' \
    "${TESTBED}/config-agent-templates.toml" > "${base}" \
    || ! grep -qxF "host_share_dirs = [\"${SHARE}\"]" "${base}" || ! grep -qxF 'max_vms = 4' "${base}"; then
    record template-import failed "could not write ${base}"
    return
  fi
  # The config ends with the [manage] table, so the keys appended to it land there.
  { cat -- "${base}" && printf 'max_templates = 1\nmax_template_gib = 1\n'; } > "${caps}"
  { cat -- "${base}" && printf '\n[limits]\nmax_wait_secs = 1\nmax_transfers = 1\n'; } > "${slow}"
  printf '{"share": "%s"}\n' "${SHARE}" > "${WORK}/vars.json"
  before=$(pool_volumes)
  run_case template-import-refusals "${base}"
  after=$(pool_volumes)
  [[ ${before} == "${after}" ]] || record template-import-refusals failed "a refused import left a volume in ${POOL}"
  run_case template-import-caps "${caps}"
  run_case template-import "${slow}"
  run_case template-import-vms "${base}"
  # The UEFI case needs the TPM gate.
  if tpm_gate_passes; then
    run_case template-import-uefi-tpm "${base}"
  else
    record template-import-uefi-tpm skipped "the TPM gate fails on this host"
  fi
  # The templates of the cases above count toward max_templates, which the expiry case's own import would pass, so
  # they go first. The expiry case needs a listed VM in allowed_vms, for its list_vms to show, and deletes its template.
  delete_test_templates template-import "${base}" t-ticap t-tirand t-tirand2 t-tideb t-tiut
  ensure_listed || record template-import-expiry failed "could not define t-listed"
  run_case template-import-expiry "${base}"
  [[ -z $(vols_named '^t-tixv') ]] || record template-import-expiry failed "the sweep left volumes of t-tixv: $(vols_named '^t-tixv' | tr '\n' ' ')"
  delete_test_templates template-import "${base}" t-tixp
  vsh pool-refresh "${POOL}" > /dev/null || record template-import-vms failed "could not refresh the pool"
  after=$(pool_volumes)
  [[ ${before} == "${after}" ]] \
    || record template-import-vms failed "the pool lists other volumes than before the cases: $(diff <(echo "${before}") <(echo "${after}") | tr '\n' ' ')"
  check_import_eof "${slow}"
  rm -f -- "${WORK:?}/vars.json"
}

# template-import-eof starts the import of random3g.img as t-tishut and ends the client's input while it copies, as an MCP
# client that exits does, so the server exits during the import. The server must abort the upload stream, delete the
# volume and the record the import made, and exit. libvirt before 12.8.0 hangs on a connection that closes with an
# upload stream open, and stays hung until libvirtd restarts, so the check asks libvirtd within 10 seconds whether it
# answers, and runs no other libvirt call when it does not. Then no tpl@t-tishut volume may remain, and the server's log
# must say that every copy ended. $1 is the config with max_wait_secs 1, so that the import replies with a transfer.
check_import_eof() { # slow
  local label=template-import-eof
  run_case "${label}" "$1"
  if ! timeout 10 virsh -q -c "${URI}" version > /dev/null 2>&1; then
    record "${label}" failed "virsh version got no answer within 10 s after the server exited during an import; libvirtd may be hung on an open upload stream, and needs a restart"
    return
  fi
  timeout 60 virsh -q -c "${URI}" pool-refresh "${POOL}" > /dev/null 2>&1 \
    || record "${label}" failed "could not refresh the pool"
  [[ -z $(vols_named '^tpl@t-tishut') ]] \
    || record "${label}" failed "the import left volumes: $(vols_named '^tpl@t-tishut' | tr '\n' ' ')"
  grep -q 'every copy has ended' "${WORK}/logs/${label}.err" \
    || record "${label}" failed "the server's log does not say that every copy ended, see ${WORK}/logs/${label}.err"
  delete_test_templates "${label}" "$1" t-tishut
}

# template-delete runs template_delete under config-agent-templates.toml with host_share_dirs set to ${SHARE}, a config
# template debian13, and max_wait_secs 1. The unit first makes tpl@t-tdbroken.meta, a 64 KiB volume of x bytes that no
# record parses from, which the case deletes through the tool. The case imports tiny.qcow2 as t-tdone, refuses to
# delete it while t-tdv1 backs onto it, deletes it after t-tdv1 is gone, refuses a config template and bad names, and
# refuses t-tdrun, an import of random3g.img that still runs, until it has finished. What a failed case leaves goes
# through the tool as well, and the pool lists what it listed before.
unit_template_delete() {
  local config=${WORK}/config-template-delete.toml junk=${WORK}/t-tdbroken.meta before after
  if has_vol tpl@t-tdbroken.meta; then
    record template-delete failed "tpl@t-tdbroken.meta already exists; delete it first"
    return
  fi
  if ! build_share_images; then
    record template-delete failed "could not build the images in ${SHARE}"
    return
  fi
  if ! sed -e "s|^host_share_dirs = \\[\\]\$|host_share_dirs = [\"${SHARE}\"]|" -e 's/^max_vms = 3$/max_vms = 4/' \
    "${TESTBED}/config-agent-templates.toml" > "${config}" \
    || ! grep -qxF "host_share_dirs = [\"${SHARE}\"]" "${config}" || ! grep -qxF 'max_vms = 4' "${config}"; then
    record template-delete failed "could not write ${config}"
    return
  fi
  # The config ends with the [manage] table; its template and the limits follow it.
  printf '\n[manage.templates.debian13]\nvolume = "tpl-debian13.qcow2"\ndescription = "Debian 13"\n\n[limits]\nmax_wait_secs = 1\n' >> "${config}"
  before=$(pool_volumes)
  head -c 65536 /dev/zero | tr '\0' x > "${junk}"
  if ! vsh vol-create-as "${POOL}" tpl@t-tdbroken.meta 65536 --format raw > /dev/null \
    || ! vsh vol-upload --pool "${POOL}" tpl@t-tdbroken.meta "${junk}" > /dev/null; then
    record template-delete failed "could not make tpl@t-tdbroken.meta"
    return
  fi
  printf '{"share": "%s"}\n' "${SHARE}" > "${WORK}/vars.json"
  run_case template-delete "${config}"
  delete_test_templates template-delete "${config}" t-tdone t-tdbroken t-tdrun
  after=$(pool_volumes)
  [[ ${before} == "${after}" ]] \
    || record template-delete failed "the pool lists other volumes than before the case: $(diff <(echo "${before}") <(echo "${after}") | tr '\n' ' ')"
  rm -f -- "${WORK:?}/vars.json"
}

# The SHA-256 of the content of pool volume $1, read with virsh vol-download.
vol_sha() {
  vsh vol-download --pool "${POOL}" "$1" /dev/stdout | sha256sum | cut -d' ' -f1
}

# Whether the lock file $1 is free: no capture holds it. A file that does not exist is free.
capture_lock_free() {
  [[ ! -e $1 ]] || flock --nonblock --shared "$1" true
}

# The capture locks are 64 bucket files, one of which a template's name selects, so every one of them must be free. Records
# a failure under case $1 for each one that is held.
check_capture_locks_free() { # case
  local lock
  for lock in "${HOME}"/.cache/virtmanager-mcp/capture-[0-9][0-9].lock; do
    capture_lock_free "${lock}" || record "$1" failed "${lock##*/} is still held"
  done
}

# After the capture of t-cs as t-capture and of t-cb as t-capbios: what the pool holds of them and what they are. The
# captured disk has no backing file, even in libvirt's listing after a rescan; its variables are the source VM's, byte for
# byte; the source template is unchanged; the disk holds what t-cs's disk holds, which qemu-img compare reads on a flat
# copy that libvirt makes of t-cs; and the BIOS VM's TPM state is not in its template. Neither VM keeps a capture mark,
# and no capture lock is held. $1 is the SHA-256 of the source template before the run, and $2 that of t-cs's variables.
check_captured_templates() { # template_sha vars_sha
  local label=template-capture xml flat=${SHARE}/capture-flat.qcow2 copy=${SHARE}/capture-copy.qcow2 vm vol lock sum
  vsh pool-refresh "${POOL}" > /dev/null || record "${label}" failed "could not refresh the pool"
  for vol in tpl@t-capture.qcow2 tpl@t-capture.vars tpl@t-capture.meta tpl@t-capbios.qcow2 tpl@t-capbios.meta; do
    has_vol "${vol}" || record "${label}" failed "${vol} is not in the pool"
  done
  has_vol tpl@t-capbios.tpm && record "${label}" failed "a template carries TPM state: tpl@t-capbios.tpm"
  has_vol tpl@t-capbios.vars && record "${label}" failed "the BIOS template has variables: tpl@t-capbios.vars"
  if xml=$(vsh vol-dumpxml --pool "${POOL}" tpl@t-capture.qcow2); then
    [[ $(xmllint --xpath 'count(//backingStore/path)' - <<< "${xml}") == 0 ]] \
      || record "${label}" failed "tpl@t-capture.qcow2 names a backing file after a rescan"
    [[ $(xmllint --xpath 'string(//target/format/@type)' - <<< "${xml}") == qcow2 ]] \
      || record "${label}" failed "tpl@t-capture.qcow2 is not a qcow2 volume"
  else
    record "${label}" failed "could not read tpl@t-capture.qcow2"
  fi
  sum=$(vol_sha tpl@t-capture.vars) && [[ ${sum} == "$2" ]] \
    || record "${label}" failed "tpl@t-capture.vars (${sum:-unreadable}) differs from t-cs.vars ($2)"
  echo "checksum: tpl@t-capture.vars ${sum:-unreadable}, t-cs.vars $2"
  sum=$(vol_sha "${TEMPLATE}") && [[ ${sum} == "$1" ]] \
    || record "${label}" failed "${TEMPLATE} changed during the capture: ${sum:-unreadable}, was $1"
  echo "checksum: ${TEMPLATE} ${sum:-unreadable} before and after the capture"
  rm -f -- "${flat}" "${copy}"
  if vsh vol-clone --pool "${POOL}" t-cs-g1.qcow2 t-flat.qcow2 > /dev/null \
    && vsh vol-download --pool "${POOL}" t-flat.qcow2 "${flat}" > /dev/null \
    && vsh vol-download --pool "${POOL}" tpl@t-capture.qcow2 "${copy}" > /dev/null; then
    [[ $(qemu-img info --output=json "${copy}" | jq -r '."backing-filename" // "none"') == none ]] \
      || record "${label}" failed "the downloaded copy names a backing file"
    qemu-img check "${copy}" > /dev/null 2>&1 || record "${label}" failed "qemu-img check finds tpl@t-capture.qcow2 damaged"
    if qemu-img compare -f qcow2 -F qcow2 "${flat}" "${copy}" > "${WORK}/logs/template-capture-compare.out" 2>&1; then
      echo "qemu-img compare: tpl@t-capture.qcow2 and a flat copy of t-cs-g1.qcow2 hold the same disk"
    else
      record "${label}" failed "tpl@t-capture.qcow2 differs from t-cs's disk: $(cat -- "${WORK}/logs/template-capture-compare.out")"
    fi
  else
    record "${label}" failed "could not make or download the copies to compare"
  fi
  rm -f -- "${flat}" "${copy}"
  has_vol t-flat.qcow2 && { vsh vol-delete --pool "${POOL}" t-flat.qcow2 > /dev/null || record "${label}" failed "could not delete t-flat.qcow2"; }
  for vm in t-cs t-cb; do
    [[ -z $(owner_attr "${vm}" capturing) ]] || record "${label}" failed "${vm} keeps a capture mark"
  done
  check_capture_locks_free "${label}"
}

# After template-captured.json made t-cd1 and t-cd2 from the captured template t-capture: each VM's persistent definition
# is the explicit loader form (no firmware attribute and no <firmware> features, a secure pflash loader that is the code
# file t-cs ran with, as t-cs's own owner element records it, and an <nvram> whose template is tpl@t-capture.vars and whose file is the VM's own <vm>.vars in
# the pool); its owner element carries the template's name, the capture ID that the capture replied with ($2 reads it
# from vars.json), the code path and its SHA-256; its variables file exists; and the template's variables did not
# change. $1 is the SHA-256 of tpl@t-capture.vars before the VMs, which is that of t-cs's variables.
check_captured_vms() { # vars_sha
  local label=template-captured vm xml code sum id pool src_code src_sum
  pool=$(pool_path)
  id=$(jq -r '.transfer // empty' "${WORK}/vars.json")
  [[ -n ${id} ]] || record "${label}" failed "vars.json holds no capture ID"
  # The file t-cs ran with, as the owner element of t-cs recorded at its first start, which the capture copied into the
  # template's record. The VMs must run that file, as their definitions and their own records say.
  src_code=$(owner_attr t-cs firmware_code)
  src_sum=$(owner_attr t-cs firmware_sha256)
  [[ -n ${src_code} && -n ${src_sum} ]] || record "${label}" failed "t-cs's owner element holds no firmware record"
  vsh pool-refresh "${POOL}" > /dev/null || record "${label}" failed "could not refresh the pool"
  for vm in t-cd1 t-cd2; do
    xml=${WORK}/${vm}.captured.xml
    vsh dumpxml --inactive "${vm}" > "${xml}" || {
      record "${label}" failed "could not read the definition of ${vm}"
      continue
    }
    [[ -z $(xmllint --xpath 'string(//os/@firmware)' "${xml}") && $(xmllint --xpath 'count(//os/firmware)' "${xml}") == 0 ]] \
      || record "${label}" failed "${vm} is defined by autoselection, see ${xml}"
    code=$(xmllint --xpath 'string(//os/loader)' "${xml}")
    [[ $(xmllint --xpath 'string(//os/loader/@secure)' "${xml}") == yes && $(xmllint --xpath 'string(//os/loader/@type)' "${xml}") == pflash ]] \
      || record "${label}" failed "${vm}'s loader is not a secure pflash loader, see ${xml}"
    [[ $(xmllint --xpath 'string(//os/nvram/@template)' "${xml}") == "${pool}/tpl@t-capture.vars" &&
    $(xmllint --xpath 'string(//os/nvram/@templateFormat)' "${xml}") == raw &&
    $(xmllint --xpath 'string(//os/nvram)' "${xml}") == "${pool}/${vm}.vars" ]] \
      || record "${label}" failed "${vm}'s <nvram> is not the template's variables for ${pool}/${vm}.vars, see ${xml}"
    [[ $(xmllint --xpath 'string(//features/smm/@state)' "${xml}") == on ]] \
      || record "${label}" failed "${vm} has a secure loader without <smm state='on'/>"
    [[ $(owner_attr "${vm}" template) == t-capture && $(owner_attr "${vm}" capture_id) == "${id}" ]] \
      || record "${label}" failed "${vm}'s owner element does not name template t-capture and capture ID '${id}'"
    [[ -n ${code} && ${code} == "${src_code}" && $(owner_attr "${vm}" firmware_code) == "${src_code}" ]] \
      || record "${label}" failed "${vm}'s loader '${code}' or firmware_code is not the file t-cs ran with, '${src_code}'"
    sum=$(sha256sum -- "${code}" | cut -d' ' -f1)
    [[ -n ${sum} && ${sum} == "${src_sum}" && $(owner_attr "${vm}" firmware_sha256) == "${sum}" ]] \
      || record "${label}" failed "${vm}'s firmware_sha256 is not the SHA-256 of ${code} that t-cs recorded, '${src_sum}'"
    has_vol "${vm}.vars" || record "${label}" failed "${vm}.vars is not in the pool"
    echo "${vm}: loader ${code}, owner capture_id $(owner_attr "${vm}" capture_id)"
  done
  sum=$(vol_sha tpl@t-capture.vars) && [[ ${sum} == "$1" ]] \
    || record "${label}" failed "tpl@t-capture.vars changed while VMs started from it: ${sum:-unreadable}, was $1"
  echo "checksum: tpl@t-capture.vars ${sum:-unreadable} after the VMs"
  vsh domstate t-cdx > /dev/null 2>&1 && record "${label}" failed "a refused create left the VM t-cdx"
  return 0
}

# While a capture copies, polls for $1 seconds what libvirt answers to a rescan of the pool and to a download of the first
# bytes of a volume, and writes one line per answer to the log $2. libvirt refuses the rescan while a volume copy runs and
# must not refuse the download, which the checks of a finished copy rely on.
probe_pool_during_copy() { # seconds log
  local end=$((SECONDS + $1)) out
  : > "$2"
  while ((SECONDS < end)); do
    if out=$(vsh pool-refresh "${POOL}" 2>&1); then
      echo "$(date +%T) refresh: ok" >> "$2"
    else
      echo "$(date +%T) refresh: ${out//$'\n'/ }" >> "$2"
    fi
    if out=$(vsh vol-download --pool "${POOL}" --length 4096 "${TEMPLATE}" /dev/null 2>&1); then
      echo "$(date +%T) download: ok" >> "$2"
    else
      echo "$(date +%T) download: ${out//$'\n'/ }" >> "$2"
    fi
    sleep 1
  done
}

# Writes the first 4 KiB of a qcow2 image that names /etc/hostname as its backing file to the file $1.
make_backing_header() { # file
  local full=$1.full
  rm -f -- "${full}" \
    && qemu-img create -q -f qcow2 -b /etc/hostname -F raw "${full}" 1M \
    && head -c 4096 -- "${full}" > "$1" \
    && rm -f -- "${full}"
}

# A capture of t-cr, a VM made from an 8 GiB random image that the unit imports as t-capsrc, copies for long enough that
# the calls of template-capture-busy.json land inside it. While one template copy runs, a second import or capture is
# refused, and so is template_delete, each naming the copy, while create_vm makes the UEFI VM t-cy, which the case
# deletes once the copy has finished, and the first start of the UEFI VM t-cu, made in the prepare case, still records
# its firmware. A script loop polls libvirt meanwhile: it must refuse a
# rescan of the pool with its asynchronous-jobs message and must not refuse a download of a volume's first bytes. The
# check ends with the templates and the VM deleted. $1 is the config of the unit and $2 its config with max_wait_secs 1.
check_capture_busy() { # base slow
  local label=template-capture-busy probe=${WORK}/logs/template-capture-pool-probe.out pid dir free
  dir=$(pool_path)
  free=$(df --output=avail -BG -- "${dir}" | tail -n 1 | tr -dc '0-9')
  if ((free < 30)); then
    record "${label}" failed "needs 30 GiB free in ${dir}; it has ${free} GiB"
    return
  fi
  if [[ ! -s ${SHARE}/random8g.img ]]; then
    rm -f -- "${SHARE:?}/random8g.part"
    if ! dd if=/dev/urandom of="${SHARE}/random8g.part" bs=1M count=8192 status=none \
      || ! mv -- "${SHARE}/random8g.part" "${SHARE}/random8g.img"; then
      record "${label}" failed "could not make ${SHARE}/random8g.img"
      return
    fi
  fi
  printf '{"share": "%s"}\n' "${SHARE}" > "${WORK}/vars.json"
  run_case template-capture-busy-prepare "$2"
  probe_pool_during_copy 60 "${probe}" &
  pid=$!
  run_case "${label}" "$2"
  wait "${pid}"
  rm -f -- "${WORK:?}/vars.json"
  echo "pool probe: $(grep -c 'refresh: .*asynchronous jobs' "${probe}") rescans refused with the asynchronous-jobs message, $(grep -c 'download: ok' "${probe}") downloads that worked, $(grep -c 'download: [^o]' "${probe}") downloads refused" \
    | tee -a "${probe}"
  if grep -q 'download: [^o]' "${probe}"; then
    record "${label}" failed "libvirt refused a download while a copy ran, see ${probe}"
  fi
  if ! grep -q 'refresh: .*asynchronous jobs' "${probe}"; then
    record "${label}" failed "libvirt never refused a rescan while a copy ran, so the busy-pool calls proved nothing, see ${probe}"
  fi
  # t-cu started during the copy, and still has the record of its first start.
  check_firmware_record t-cu off "${label}"
  run_case template-capture-busy-after "$1"
  delete_test_templates "${label}" "$1" t-caprace t-capafter t-capsrc
}

# template-capture captures VMs into templates, under config-templates.toml with agent_templates on, max_vms 8 and
# max_wait_secs 1. The prepare case makes t-cs from debian13-uefi, has its guest write a marker file, 1.5 GiB of random data
# and an EFI variable, refuses a capture while it runs, and shuts it off; it also makes t-cb (BIOS with a TPM) and t-cv
# (UEFI), which this unit starts once with virsh so that the server's first start did not record its firmware. The
# refusals run with max_template_gib 1. The main case captures t-cs, which replies with a transfer, and t-cb, which
# finishes within the call. Between it and the case that boots t-cs again, this unit checks the templates (see
# check_captured_templates), so nothing writes t-cs in between. The count case runs with max_templates 2. After the case
# that boots t-cs again, template-captured makes two VMs from t-capture, which the unit checks (check_captured_vms) and
# deletes. The unit deletes the templates and VMs and checks that the pool lists what it listed before.
unit_template_capture() {
  local base=${WORK}/config-template-capture.toml gib=${WORK}/config-template-capture-gib.toml
  local count=${WORK}/config-template-capture-count.toml slow=${WORK}/config-template-capture-slow.toml
  local avail before after template_sha vars_sha free dir header=${WORK}/t-cx-vars-header.bin probe pid fmt backing
  avail=$(avail_mib)
  if ((avail < 2048)); then
    record template-capture failed "needs 2048 MiB of available memory; the host has ${avail} MiB"
    return
  fi
  mkdir -p -- "${SHARE}" || {
    record template-capture failed "could not make ${SHARE}"
    return
  }
  for dir in "$(pool_path)" "${SHARE}"; do
    free=$(df --output=avail -BG -- "${dir}" | tail -n 1 | tr -dc '0-9')
    if ((free < 10)); then
      record template-capture failed "needs 10 GiB free in ${dir}; it has ${free} GiB"
      return
    fi
  done
  if [[ -n $(vols_named '^tpl@.*\.meta$') ]]; then
    record template-capture failed "the pool holds agent-made templates already, which would change the cap cases"
    return
  fi
  # template-capture-refusals captures t-listed, an unowned VM, which an earlier unit may not have defined.
  ensure_listed || record template-capture failed "could not define t-listed"
  if ! sed -e 's/^snapshots = true$/&\nagent_templates = true/' -e 's/^max_vms = 3$/max_vms = 8/' \
    "${TESTBED}/config-templates.toml" > "${base}" \
    || ! grep -qxF 'agent_templates = true' "${base}" || ! grep -qxF 'max_vms = 8' "${base}"; then
    record template-capture failed "could not write ${base}"
    return
  fi
  if ! build_share_images; then
    record template-capture failed "could not build the images in ${SHARE}"
    return
  fi
  if ! sed -e 's/^agent_templates = true$/&\nmax_template_gib = 1/' "${base}" > "${gib}" \
    || ! sed -e 's/^agent_templates = true$/&\nmax_templates = 2/' "${base}" > "${count}" \
    || ! { sed -e "s|^read_only = false\$|&\nhost_share_dirs = [\"${SHARE}\"]|" "${base}" && printf '\n[limits]\nmax_wait_secs = 1\n'; } > "${slow}" \
    || ! grep -qxF 'max_template_gib = 1' "${gib}" || ! grep -qxF 'max_templates = 2' "${count}" \
    || ! grep -qxF "host_share_dirs = [\"${SHARE}\"]" "${slow}"; then
    record template-capture failed "could not write the configs"
    return
  fi
  before=$(pool_volumes)
  template_sha=$(vol_sha "${TEMPLATE}") || {
    record template-capture failed "could not read ${TEMPLATE}"
    return
  }
  run_case template-capture-prepare "${base}"
  vars_sha=
  if vsh start t-cv > /dev/null; then
    wait_until 30 is_state t-cv running || record template-capture-refusals failed "t-cv did not start with virsh"
    vsh destroy t-cv > /dev/null || record template-capture-refusals failed "could not stop t-cv"
  else
    record template-capture-refusals failed "virsh could not start t-cv"
  fi
  vsh pool-refresh "${POOL}" > /dev/null || record template-capture failed "could not refresh the pool"
  vars_sha=$(vol_sha t-cs.vars) || record template-capture failed "could not read t-cs.vars"
  # t-cx is a UEFI VM whose first start the server made, so it has its firmware record. Its variables file then gets the
  # header of a qcow2 image with a backing file, written from the host while the VM is shut off, as a guest with Secure
  # Boot off could write it into its flash. The capture must refuse it, and nothing may be left of the attempt.
  run_case template-capture-vars-start "${base}"
  check_firmware_record t-cx off template-capture-vars-start
  if make_backing_header "${header}" \
    && vsh pool-refresh "${POOL}" > /dev/null \
    && vsh vol-upload --pool "${POOL}" t-cx.vars "${header}" > /dev/null \
    && vsh pool-refresh "${POOL}" > /dev/null; then
    probe=$(vsh vol-dumpxml --pool "${POOL}" t-cx.vars)
    fmt=$(xmllint --xpath 'string(//target/format/@type)' - <<< "${probe}")
    backing=$(xmllint --xpath 'string(//backingStore/path)' - <<< "${probe}")
    echo "libvirt reports t-cx.vars after the header write and a rescan: format '${fmt}', backing file '${backing}', capacity $(xmllint --xpath 'string(//capacity)' - <<< "${probe}")" \
      | tee -a "${WORK}/logs/template-capture-vars.out"
    run_case template-capture-vars "${base}"
    vsh pool-refresh "${POOL}" > /dev/null || record template-capture-vars failed "could not refresh the pool"
    [[ -z $(vols_named '^tpl@t-capvars') ]] \
      || record template-capture-vars failed "the refused capture left volumes: $(vols_named '^tpl@t-capvars' | tr '\n' ' ')"
    [[ -z $(owner_attr t-cx capturing) ]] || record template-capture-vars failed "t-cx keeps a capture mark"
  else
    record template-capture-vars failed "could not write the doctored header into t-cx.vars"
  fi
  run_case template-capture-refusals "${gib}"
  run_case template-capture "${slow}"
  check_captured_templates "${template_sha}" "${vars_sha}"
  run_case template-capture-count "${count}"
  run_case template-capture-after "${base}"
  run_case template-captured "${base}"
  check_captured_vms "${vars_sha}"
  run_case template-captured-delete "${base}"
  delete_test_templates template-capture "${base}" t-capture t-capbios
  check_capture_busy "${base}" "${slow}"
  run_case template-capture-delete "${base}"
  vsh pool-refresh "${POOL}" > /dev/null || record template-capture-delete failed "could not refresh the pool"
  after=$(pool_volumes)
  [[ ${before} == "${after}" ]] \
    || record template-capture-delete failed "the pool lists other volumes than before the cases: $(diff <(echo "${before}") <(echo "${after}") | tr '\n' ' ')"
}

# Waits up to $2 seconds, polling five times a second, until volume $1 is in the pool.
wait_for_vol() { # volume secs
  local end=$((SECONDS + $2))
  until has_vol "$1"; do
    ((SECONDS < end)) || return 1
    sleep 0.2
  done
}

# Whether libvirt takes a rescan of the pool, which it refuses while a volume copy runs.
pool_refreshes() { vsh pool-refresh "${POOL}" > /dev/null 2>&1; }

# Prints the capture lock file that the capture mark of VM $1 names, empty when the VM has no mark. The mark's last field
# is the path with each byte but letters, digits and "-._~" written as %XX.
marked_lock_path() { # vm
  local field
  field=$(owner_attr "$1" capturing | cut -d: -f6)
  [[ -n ${field} ]] && printf '%b\n' "${field//%/\\x}"
}

# The capture of t-rr as t-race, which template-capture-race.json starts and then waits on, while it copies. t-rr is a UEFI
# VM, so that the copy has a second volume to watch, its variables. A start of the VM during the copy is the race the
# design names, and qemu refuses it: the copy holds the disk's image lock. The script then writes t-rr.vars back with its
# own bytes, which libvirt allows because only the disk volume is in use, and the capture's last step finds the new
# modification time. It fails the capture, deletes its volumes, and clears the mark.
check_capture_race() { # config
  local label=template-capture-race log=${WORK}/logs/template-capture-race-virsh.out out vars=${WORK}/t-rr.vars.bin
  start_case "${label}" "$1" || return
  if wait_for_vol tpl@t-race.qcow2 60; then
    if out=$(vsh start t-rr 2>&1); then
      vsh destroy t-rr > /dev/null
      record "${label}" failed "virsh started t-rr during the copy, which the image lock should refuse"
    else
      echo "virsh start t-rr during the copy: ${out//$'\n'/ }" | tee "${log}"
      [[ ${out} == *'Failed to get "write" lock'* ]] \
        || record "${label}" failed "virsh start was refused for another reason than qemu's image lock, see ${log}"
    fi
    if ! vsh vol-download --pool "${POOL}" t-rr.vars "${vars}" > /dev/null \
      || ! vsh vol-upload --pool "${POOL}" t-rr.vars "${vars}" > /dev/null; then
      record "${label}" failed "could not write t-rr.vars back during the copy"
    fi
    echo "t-rr.vars written back during the copy at $(date +%T)"
    rm -f -- "${vars}"
  else
    record "${label}" failed "tpl@t-race.qcow2 did not appear in 60 s, so no capture ran"
  fi
  finish_case "${label}"
  wait_until 60 pool_refreshes || record "${label}" failed "libvirt still refuses a rescan of the pool"
  [[ -z $(vols_named '^tpl@t-race') ]] \
    || record "${label}" failed "the failed capture left volumes: $(vols_named '^tpl@t-race' | tr '\n' ' ')"
  [[ -z $(owner_attr t-rr capturing) ]] || record "${label}" failed "t-rr keeps a capture mark"
  check_capture_locks_free "${label}"
}

# The server of a capture of t-rk as t-kill dies with kill -9 while the copy runs, so the capture lock is let go with
# nothing cleared: t-rk keeps its mark, and the record says building. libvirt goes on with the copy without the server.
# Another process then holds the capture lock (flock, on the file the mark names), as a live capture would, and
# template-capture-kill-held.json finds the mark live and the delete refused. Once that holder is gone,
# template-capture-kill-after.json finds the mark stale, clears it with a start of t-rk, and deletes the template.
check_capture_kill() { # config
  local label=template-capture-kill lock='' holder
  start_case "${label}" "$1" || return
  if wait_for_vol tpl@t-kill.qcow2 60; then
    lock=$(marked_lock_path t-rk)
    if [[ -z ${lock} ]]; then
      record "${label}" failed "t-rk has no capture mark while its capture copies"
    elif capture_lock_free "${lock}"; then
      record "${label}" failed "no capture held ${lock} before the kill, so the copy was over and the kill proves nothing"
    fi
  else
    record "${label}" failed "tpl@t-kill.qcow2 did not appear in 60 s, so no capture ran"
  fi
  echo "kill -9 of server ${CASE_SERVER} at $(date +%T)"
  kill -9 "${CASE_SERVER}" || record "${label}" failed "could not kill the server ${CASE_SERVER}"
  finish_case "${label}" killed
  wait_until 120 pool_refreshes || record "${label}" failed "libvirt still refuses a rescan of the pool two minutes after the kill"
  [[ -n ${lock} ]] || return
  capture_lock_free "${lock}" || record "${label}" failed "${lock##*/} is held after the server died"
  [[ -n $(owner_attr t-rk capturing) ]] || record "${label}" failed "the killed capture's mark is gone before any call cleared it"
  has_vol tpl@t-kill.meta || record "${label}" failed "the killed capture left no record"
  flock --exclusive --no-fork "${lock}" sleep 120 &
  holder=$!
  wait_until 10 capture_lock_held "${lock}" || record "${label}" failed "could not take ${lock} from the shell"
  run_case template-capture-kill-held "$1"
  kill "${holder}" 2> /dev/null
  wait "${holder}" 2> /dev/null
  capture_lock_free "${lock}" || record "${label}" failed "${lock##*/} is still held after the shell let it go"
  run_case template-capture-kill-after "$1"
  vsh pool-refresh "${POOL}" > /dev/null || record "${label}" failed "could not refresh the pool"
  [[ -z $(vols_named '^tpl@t-kill') ]] \
    || record "${label}" failed "template_delete left volumes: $(vols_named '^tpl@t-kill' | tr '\n' ' ')"
  [[ -z $(owner_attr t-rk capturing) ]] || record "${label}" failed "t-rk keeps a capture mark after the next call"
  check_capture_locks_free "${label}"
}

# Whether lock file $1 is held.
capture_lock_held() { ! capture_lock_free "$1"; }

# template-capture-live.json makes t-rl with a lifetime of one minute, waits until that is nearly over, and captures it as
# t-live while the case's calls on t-rl are refused. When t-rl's expiry time has come, with the copy still running, the
# sweep command runs: it must leave t-rl alone and say why. Once the capture is over, a second sweep deletes t-rl.
check_capture_live() { # config
  local label=template-capture-live sweep=${WORK}/logs/template-capture-live-sweep.log at='' end
  start_case "${label}" "$1" || return
  end=$((SECONDS + 30))
  until at=$(owner_attr t-rl expires) && [[ -n ${at} ]]; do
    ((SECONDS < end)) || break
    sleep 0.2
  done
  if [[ -z ${at} ]]; then
    record "${label}" failed "t-rl has no expiry time"
  elif wait_for_vol tpl@t-live.qcow2 100; then
    while (($(date +%s) < at)); do sleep 0.2; done
    "${BIN}" --config "${CASE_CONFIG}" sweep > "${sweep}" 2>&1 || record "${label}" failed "the sweep exited with an error, see ${sweep}"
    echo "sweep at $(date +%T), $(($(date +%s) - at)) s after t-rl's expiry time, while t-live copies"
    grep -E "the sweep leaves VM .* for a later sweep: VM 't-rl' is being captured into template 't-live'" "${sweep}" \
      || record "${label}" failed "the sweep did not leave t-rl for the capture, see ${sweep}"
  else
    record "${label}" failed "tpl@t-live.qcow2 did not appear in 100 s, so no capture ran"
  fi
  finish_case "${label}"
  [[ -z $(owner_attr t-rl capturing) ]] || record "${label}" failed "t-rl keeps a capture mark"
  vsh dominfo t-rl > /dev/null 2>&1 || record "${label}" failed "t-rl is gone, which only a sweep during the copy could have done"
  "${BIN}" --config "${CASE_CONFIG}" sweep >> "${sweep}" 2>&1 || record "${label}" failed "the second sweep exited with an error, see ${sweep}"
  grep -E "expired VM 't-rl' .* deleted" "${sweep}" | cut -c1-120 \
    || record "${label}" failed "the sweep after the capture did not delete t-rl, see ${sweep}"
  vsh dominfo t-rl > /dev/null 2>&1 && record "${label}" failed "t-rl still exists after the sweep that followed the capture"
  check_capture_locks_free "${label}"
}

# template-capture-races covers what happens to a capture's mark and volumes when something else touches the VM, on a VM
# whose 3 GiB of random data make the copy last several seconds. It runs under config-templates.toml with agent_templates
# on, max_vms 8, host_share_dirs and max_wait_secs 2, which the cases rely on: a call that starts a capture returns after
# two seconds with the transfer running. The raw-disk cases come first, since no template copy may run while create_vm
# copies a disk_image. They make t-rm from the raw debian13.img, have its guest write the qcow2 magic and a backing path
# over the start of its disk, and need the refusal; the second then has this script write a whole qcow2 header with a
# backing file, as libvirt reads one, from the host. The prepare case imports random3g.img as t-rsrc and makes t-rr (UEFI)
# and t-rk from it, and then comes one capture each for the race, the kill, and the live capture (see check_capture_race,
# check_capture_kill and check_capture_live). The unit deletes the VMs and templates and checks that the pool lists what it
# listed before.
unit_template_capture_races() {
  local label=template-capture-races cfg=${WORK}/config-template-capture-races.toml header=${WORK}/t-rm-header.bin
  local avail before after free dir
  avail=$(avail_mib)
  if ((avail < 2048)); then
    record "${label}" failed "needs 2048 MiB of available memory; the host has ${avail} MiB"
    return
  fi
  mkdir -p -- "${SHARE}" || {
    record "${label}" failed "could not make ${SHARE}"
    return
  }
  for dir in "$(pool_path)" "${SHARE}"; do
    free=$(df --output=avail -BG -- "${dir}" | tail -n 1 | tr -dc '0-9')
    if ((free < 12)); then
      record "${label}" failed "needs 12 GiB free in ${dir}; it has ${free} GiB"
      return
    fi
  done
  if [[ -n $(vols_named '^tpl@.*\.meta$') ]]; then
    record "${label}" failed "the pool holds agent-made templates already, which would show in the template lists"
    return
  fi
  if ! build_share_images; then
    record "${label}" failed "could not build the images in ${SHARE}"
    return
  fi
  if ! { sed -e 's/^snapshots = true$/&\nagent_templates = true/' -e 's/^max_vms = 3$/max_vms = 8/' \
    -e "s|^read_only = false\$|&\nhost_share_dirs = [\"${SHARE}\"]|" "${TESTBED}/config-templates.toml" \
    && printf '\n[limits]\nmax_wait_secs = 2\n'; } > "${cfg}" \
    || ! grep -qxF 'agent_templates = true' "${cfg}" || ! grep -qxF 'max_vms = 8' "${cfg}" \
    || ! grep -qxF "host_share_dirs = [\"${SHARE}\"]" "${cfg}" || ! grep -qxF 'max_wait_secs = 2' "${cfg}"; then
    record "${label}" failed "could not write ${cfg}"
    return
  fi
  before=$(pool_volumes)
  printf '{"share": "%s"}\n' "${SHARE}" > "${WORK}/vars.json"
  run_case template-capture-magic "${cfg}"
  if make_backing_header "${header}" \
    && vsh pool-refresh "${POOL}" > /dev/null \
    && vsh vol-upload --pool "${POOL}" t-rm.img "${header}" > /dev/null; then
    run_case template-capture-magic-header "${cfg}"
  else
    record template-capture-magic-header failed "could not write the qcow2 header into t-rm.img"
  fi
  vsh pool-refresh "${POOL}" > /dev/null || record template-capture-magic-header failed "could not refresh the pool"
  [[ -z $(vols_named '^tpl@t-') ]] \
    || record template-capture-magic-header failed "the refused captures left volumes: $(vols_named '^tpl@t-' | tr '\n' ' ')"
  run_case template-capture-races-prepare "${cfg}"
  check_capture_race "${cfg}"
  check_capture_kill "${cfg}"
  check_capture_live "${cfg}"
  run_case template-capture-races-after "${cfg}"
  rm -f -- "${WORK:?}/vars.json" "${header}"
  delete_test_templates "${label}" "${cfg}" t-live t-race t-kill t-rsrc
  vsh pool-refresh "${POOL}" > /dev/null || record "${label}" failed "could not refresh the pool"
  after=$(pool_volumes)
  [[ ${before} == "${after}" ]] \
    || record "${label}" failed "the pool lists other volumes than before the cases: $(diff <(echo "${before}") <(echo "${after}") | tr '\n' ' ')"
}

# trial-deb13 is outside config-templates.toml's allowed_vms. It starts from virsh while the case's server runs and
# creates t-dh, whose start is the positive control: the worker records events in that run, and no reply names
# trial-deb13.
unit_diag_hidden() {
  local starter
  if ! trial_shut_off; then
    record diag-hidden failed "could not shut trial-deb13 off"
    return
  fi
  (
    sleep 10
    vsh start trial-deb13 > /dev/null
  ) &
  starter=$!
  run_case diag-hidden config-templates.toml
  wait "${starter}" || record diag-hidden failed "virsh could not start trial-deb13 during the case"
  trial_ready || record diag-hidden failed "trial-deb13 agent did not answer afterwards"
}

avail_mib() { awk '/^MemAvailable:/ { print int($2 / 1024) }' /proc/meminfo; }

# Defines VM $1 from its XML here unless it exists, with t-inst's empty 8 GiB disk, and leaves it shut off.
screen_vm_ready() {
  if [[ $1 == t-inst ]] && ! has_vol t-inst.qcow2; then
    vsh vol-create-as "${POOL}" t-inst.qcow2 8G --format qcow2 > /dev/null || return 1
  fi
  vsh dominfo "$1" > /dev/null 2>&1 || vsh define "${TESTBED}/$1.xml" > /dev/null || return 1
  is_state "$1" running && vsh destroy "$1" > /dev/null
  wait_until 30 is_state "$1" "shut off"
}

unit_screen() { # case vm
  local need=${SCREEN_VM_MIB[$2]} avail
  if [[ -z ${OCR_MODELS} ]]; then
    record "$1" skipped "${NO_OCR_MODELS}"
    return
  fi
  [[ -f ${WORK}/config-screen.toml ]] || {
    record "$1" failed "could not write ${WORK}/config-screen.toml"
    return
  }
  screen_vm_ready "$2" || {
    record "$1" failed "could not define $2 or shut it off"
    return
  }
  avail=$(avail_mib)
  ((avail >= need)) || {
    record "$1" failed "$2 needs ${need} MiB of available memory; the host has ${avail} MiB"
    return
  }
  run_case "$1" "${WORK}/config-screen.toml"
  is_state "$2" "shut off" || vsh destroy "$2" > /dev/null || record "$1" failed "could not shut $2 off"
}

run_unit() {
  case $1 in
    console-stall) unit_console_stall ;;
    console-after-start) unit_console_after_start ;;
    templates-reset) unit_templates_reset ;;
    templates-reset-uefi) unit_templates_reset_uefi ;;
    templates-seed-raw) unit_templates_seed_raw ;;
    extra-isos) unit_extra_isos ;;
    display) unit_display ;;
    display-password) unit_display_password ;;
    hibernate) unit_hibernate ;;
    uefi-vars) unit_uefi_vars ;;
    uefi-vars-outside) unit_uefi_vars_outside ;;
    tpm) unit_tpm ;;
    snapshot-vars) unit_snapshot_vars ;;
    snapshot-revert-vars) unit_snapshot_revert_vars ;;
    reset-vars-tpm) unit_reset_vars_tpm ;;
    templates-expiry) unit_templates_expiry ;;
    templates-expiry-command) unit_templates_expiry_command ;;
    templates-outside-disk) unit_templates_outside_disk ;;
    jobs) unit_jobs ;;
    diag-crash-destroy) unit_diag_crash_destroy ;;
    diag-stats) unit_diag_stats ;;
    diag-hidden) unit_diag_hidden ;;
    agent-templates-gating) unit_agent_templates_gating ;;
    image-disk) unit_image_disk ;;
    template-import) unit_template_import ;;
    template-delete) unit_template_delete ;;
    template-capture) unit_template_capture ;;
    template-capture-races) unit_template_capture_races ;;
    transfer-* | addresses) unit_transfer "$1" ;;
    manage-lock) unit_manage_lock ;;
    memory-cap) unit_memory_cap ;;
    console-log) unit_console_log ;;
    owrt-* | mouse-refusals) unit_owrt "$1" ;;
    screen-installer) unit_screen "$1" t-inst ;;
    screen-windows) unit_screen "$1" t-win ;;
    win-exec) unit_windows ;;
    win-screen) unit_win_screen ;;
    win-network) unit_win_network ;;
    win-rdp) unit_win_rdp ;;
    smoke | guest-agent-and-snapshots | lifecycle-guardrails | write-file-mode | exec-args | console-reopen | \
      start-vm-waits-for-agent | console-closed-on-power-off | screenshot-region | screen-settled | \
      screen-no-models) unit_trial "$1" ;;
    *) run_case "$1" config-templates.toml ;;
  esac
}

# Shuts t-win11 and t-win11net off, and removes the t-* VMs, the t-* and tpl@t-* volumes and tpl-scratch.qcow2 this run
# created; never t-owrt or anything listed before.
cleanup() {
  local vm vol
  [[ -n ${WORK} ]] || return 0
  # An interrupted Windows case leaves t-win11 running, and it holds 4 GiB; t-win11net holds 8 GiB.
  if is_state t-win11 running; then
    win_shut_off > /dev/null 2>&1 || echo "cleanup: could not shut t-win11 off"
  fi
  # An interrupted win-rdp leaves Remote Desktop on in the guest's disk: run the case that turns it off first.
  if [[ -n ${RDP_ENABLED} ]] && is_state t-win11net running; then
    timeout 120 python3 -I "${TESTBED}/mcp_call.py" "${TESTBED}/cases/win-rdp-after.json" -- \
      "${BIN}" --config "${RDP_CONFIG}" >> "${WORK}/logs/cleanup.out" 2>&1 \
      || echo "cleanup: could not turn Remote Desktop off in t-win11net"
  fi
  if is_state t-win11net running; then
    win_shut_off t-win11net > /dev/null 2>&1 || echo "cleanup: could not shut t-win11net off"
  fi
  [[ -n ${ISO_DIR} ]] && rm -rf -- "${ISO_DIR:?}"
  while read -r vm; do
    [[ ${vm} == t-* && ${vm} != t-owrt ]] || continue
    grep -qxF -- "${vm}" <<< "${PRE_VMS}" && continue
    is_state "${vm}" "shut off" || vsh destroy "${vm}" > /dev/null 2>&1
    vsh undefine "${vm}" --nvram --managed-save --snapshots-metadata > /dev/null 2>&1 \
      || vsh undefine "${vm}" --managed-save --snapshots-metadata > /dev/null || echo "cleanup: could not undefine ${vm}"
  done < <(vsh list --all --name)
  # An interrupted win-push-volume leaves its disk attached to t-win11.
  if vsh dumpxml --inactive t-win11 2> /dev/null | grep -qF -- "${WIN_EXTRA_VOL}"; then
    win_detach_volume > /dev/null 2>&1 || echo "cleanup: could not detach ${WIN_EXTRA_VOL} from t-win11"
  fi
  while read -r vol; do
    [[ (${vol} == t-* && ${vol} != t-owrt.img) || ${vol} == tpl@t-* || ${vol} == tpl-scratch.qcow2 ]] || continue
    grep -qxF -- "${vol}" <<< "${PRE_VOLS}" && continue
    vsh vol-delete --pool "${POOL}" "${vol}" > /dev/null || echo "cleanup: could not delete volume ${vol}"
  done < <(vsh vol-list "${POOL}" | awk '{print $1}')
  trial_ready > /dev/null 2>&1 || echo "cleanup: trial-deb13 agent does not answer"
}

main() {
  local arg unit units=() selected=() start=${SECONDS} name status
  for arg in "$@"; do
    unit=$(unit_of "${arg}") || {
      echo "unknown case: ${arg}" >&2
      exit 2
    }
    [[ " ${selected[*]} " == *" ${unit} "* ]] || selected+=("${unit}")
  done
  for unit in "${UNITS[@]}"; do
    (($# == 0)) || [[ " ${selected[*]} " == *" ${unit} "* ]] && units+=("${unit}")
  done

  command -v virsh > /dev/null || skip_all "virsh is not installed"
  command -v python3 > /dev/null || skip_all "python3 is not installed"
  vsh uri > /dev/null 2>&1 || skip_all "virsh cannot connect to ${URI}"
  vsh pool-info "${POOL}" > /dev/null 2>&1 || skip_all "pool ${POOL} does not exist"
  vsh dominfo trial-deb13 > /dev/null 2>&1 || skip_all "VM trial-deb13 does not exist"
  has_vol "${TEMPLATE}" || skip_all "volume ${TEMPLATE} does not exist in ${POOL}"

  if command -v cargo > /dev/null; then
    (cd -- "${REPO}" && cargo build --release --locked) || {
      echo "cargo build failed" >&2
      exit 1
    }
  fi
  [[ -x ${BIN} ]] || {
    echo "missing ${BIN}; run cargo build --release --locked" >&2
    exit 1
  }

  WORK=$(mktemp -d "${TMPDIR:-/tmp}/testbed-run.XXXXXX") || exit 1
  mkdir -p "${WORK}/logs"
  PRE_VMS=$(vsh list --all --name)
  PRE_VOLS=$(vsh vol-list "${POOL}" | awk '{print $1}')
  PRE_OWNED=$(owned_vms)
  [[ -n ${PRE_OWNED} ]] && PRE_OWNED_COUNT=$(wc -l <<< "${PRE_OWNED}")
  trap cleanup EXIT
  trap 'exit 130' INT TERM
  cd -- "${WORK}" || exit 1
  echo "logs: ${WORK}/logs"
  ((PRE_OWNED_COUNT > 0)) \
    && echo "owned VMs from before the run raise max_vms by ${PRE_OWNED_COUNT}: ${PRE_OWNED//$'\n'/ }"
  if [[ -n ${OCR_MODELS} ]]; then
    write_screen_config || rm -f -- "${WORK:?}/config-screen.toml"
  else
    echo "the OCR cases are skipped: ${NO_OCR_MODELS}"
  fi

  for unit in "${units[@]}"; do
    run_unit "${unit}"
  done

  local passed=0 failed=0 skipped=0
  echo
  echo "Summary ($((SECONDS - start)) s):"
  for name in "${ORDER[@]}"; do
    status=${RESULT[${name}]}
    printf '  %-34s %s\n' "${name}" "${status}"
    case ${status} in
      passed*) ((passed++)) ;;
      skipped*) ((skipped++)) ;;
      *) ((failed++)) ;;
    esac
  done
  echo "${passed} passed, ${failed} failed, ${skipped} skipped"
  ((failed == 0))
}

main "$@"
