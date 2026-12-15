#!/usr/bin/env bash
# End-to-end checks with real VMs on a Linux host with KVM: what the unit
# tests cannot see. CI runs it after `fvm setup`; by hand:
#
#   tests/e2e/linux.sh            # uses the fvm on PATH, or FVM=/path/to/fvm
#
# Every VM it makes carries the label e2e=1 and is removed at the end.
set -uo pipefail

FVM=${FVM:-fvm}
PASSED=0
FAILED=()
WORK=$(mktemp -d)

fvm() { timeout 180 "$FVM" "$@"; }

check() {
    local name=$1
    shift
    if "$@" >"$WORK/out" 2>&1; then
        PASSED=$((PASSED + 1))
        echo "ok    $name"
    else
        FAILED+=("$name")
        echo "FAIL  $name"
        sed 's/^/      /' "$WORK/out" | tail -15
    fi
}

cleanup() {
    fvm rm -f --label e2e=1 >/dev/null 2>&1
    [[ -n ${SERVER:-} ]] && kill "$SERVER" 2>/dev/null
    rm -rf "$WORK"
}
trap cleanup EXIT

id_of() { fvm --json inspect "$1" | python3 -c 'import json,sys; print(json.load(sys.stdin)["id"])'; }

# --- one-shot runs ---------------------------------------------------------

one_shot_exit_code() {
    local out rc
    out=$(fvm run --net none alpine -- sh -c 'echo hi; exit 3')
    rc=$?
    [[ $rc == 3 && $out == hi ]]
}

stdin_reaches_the_guest() {
    [[ $(echo abc | fvm run --net none alpine -- tr a-z A-Z) == ABC ]]
}

missing_command_is_127() {
    fvm run --net none alpine -- no-such-command
    [[ $? == 127 ]]
}

nat_reaches_the_internet() {
    fvm run alpine -- wget -q -T 15 -O- http://example.com | grep -q Example
}

# A server on this machine: `nat` must not reach it, `open` must.
host_address=$(hostname -I | awk '{print $1}')
python3 -m http.server 18099 --bind 0.0.0.0 --directory "$WORK" >/dev/null 2>&1 &
SERVER=$!
sleep 1

nat_refuses_this_machine() {
    ! fvm run alpine -- wget -q -T 5 -O /dev/null "http://$host_address:18099/"
}

open_reaches_this_machine() {
    fvm run --net open alpine -- wget -q -T 5 -O /dev/null "http://$host_address:18099/"
}

parallel_runs() {
    local pids=() failures=0
    for _ in 1 2 3 4 5 6 7 8; do
        fvm run --net none --mem 256M alpine -- true &
        pids+=($!)
    done
    for pid in "${pids[@]}"; do wait "$pid" || failures=$((failures + 1)); done
    [[ $failures == 0 ]]
}

templates_restore_correctly() {
    # The first run makes a template; later ones restore it and must still
    # get their own hostname and randomness.
    fvm run --net none --mem 512M alpine -- true
    sleep 5
    local a b
    a=$(fvm run --net none --mem 512M --name tpl-a alpine -- sh -c 'hostname; head -c 8 /dev/urandom | od -An -tx1')
    b=$(fvm run --net none --mem 512M --name tpl-b alpine -- sh -c 'hostname; head -c 8 /dev/urandom | od -An -tx1')
    [[ $(head -1 <<<"$a") == tpl-a && $(head -1 <<<"$b") == tpl-b && $a != "$b" ]]
}

out_of_memory_leaves_the_agent() {
    fvm run -d --name oom --mem 256M -l e2e=1 alpine &&
        { fvm exec oom -- sh -c 'tail /dev/zero'; [[ $? == 137 ]]; } &&
        fvm exec oom -- true
}

# --- a VM to work in -------------------------------------------------------

lifecycle_keeps_the_disk() {
    fvm run -d --name life -l e2e=1 alpine &&
        fvm exec life -- sh -c 'echo kept > /root/data' &&
        fvm stop life && fvm start life &&
        [[ $(fvm exec life -- cat /root/data) == kept ]]
}

copy_both_ways() {
    echo "from host" >"$WORK/in.txt"
    fvm cp "$WORK/in.txt" life:/root/ &&
        fvm cp life:/root/in.txt "$WORK/back.txt" &&
        cmp "$WORK/in.txt" "$WORK/back.txt"
}

diff_sees_changes() {
    fvm --json diff life | grep -q '/root/data'
}

published_port() {
    fvm run -d --name web -p 18080:8080 -l e2e=1 alpine &&
        fvm exec web -- sh -c '(printf "HTTP/1.0 200 OK\r\n\r\nhello" | nc -l -p 8080 >/dev/null 2>&1 &)' &&
        sleep 1 &&
        curl -s --max-time 10 http://127.0.0.1:18080/ | grep -q hello
}

snapshot_and_fork() {
    fvm snapshot life clean &&
        fvm exec life -- rm /root/data &&
        fvm stop life && fvm restore life clean && fvm start life &&
        [[ $(fvm exec life -- cat /root/data) == kept ]] &&
        fvm fork life life2 --start || return 1
    # A fork keeps its source's labels, so the cleanup finds it too.
    [[ $(fvm exec life2 -- cat /root/data) == kept && $(fvm exec life2 -- hostname) == life2 ]]
}

shared_folder() {
    mkdir -p "$WORK/share" && echo shared >"$WORK/share/f"
    fvm run --net none -v "$WORK/share:/mnt" alpine -- sh -c 'cat /mnt/f && echo back > /mnt/g' &&
        [[ $(cat "$WORK/share/g") == back ]] || return 1
    if fvm doctor | grep -q 'older than 1.11'; then
        # This virtiofsd cannot enforce read-only: it must be refused, not
        # faked inside the guest.
        ! fvm run --net none -v "$WORK/share:/mnt:ro" alpine -- true
    else
        [[ $(fvm run --net none -v "$WORK/share:/mnt:ro" alpine -- cat /mnt/f) == shared ]] &&
            ! fvm run --net none -v "$WORK/share:/mnt:ro" alpine -- touch /mnt/h
    fi
}

build_an_image() {
    mkdir -p "$WORK/ctx" && printf 'FROM alpine\nENV GREETING=built\nRUN echo "$GREETING" > /etc/e2e\n' >"$WORK/ctx/Dockerfile"
    fvm build -t e2e/built:1 "$WORK/ctx" &&
        [[ $(fvm run --net none e2e/built:1 -- cat /etc/e2e) == built ]] &&
        fvm rmi e2e/built:1
}

daemon_crash_is_survived() {
    fvm run -d --name crash -l e2e=1 alpine || return 1
    pkill -9 -f "fvm daemon run" || return 1
    sleep 1
    # A new daemon starts on demand and finds the VM stopped, not lost.
    [[ $(fvm --json inspect crash | python3 -c 'import json,sys; print(json.load(sys.stdin)["state"])') == stopped ]] &&
        fvm start crash && fvm exec crash -- true
}

network_loss_is_reported() {
    fvm run -d --name netloss -l e2e=1 alpine || return 1
    local id
    id=$(id_of netloss)
    pkill -9 -f "passt.*$id"
    sleep 1
    fvm --json inspect netloss | grep -q 'network backend exited'
}

systemd_server() {
    # The image asks for systemd itself (LABEL fvm.init=systemd).
    fvm run -d --name srv --mem 1G -l e2e=1 ubuntu-server || return 1
    local state _
    for _ in $(seq 1 60); do
        state=$(fvm exec srv -- systemctl is-system-running 2>/dev/null)
        [[ $state == running ]] && break
        sleep 1
    done
    if [[ $state != running ]]; then
        echo "system state: $state"
        fvm exec srv -- systemctl --failed --no-pager
        return 1
    fi
    fvm exec srv -- systemctl is-active ssh.socket cron || return 1
    # A clean power-off through systemd, not the kill after the grace time.
    local start=$SECONDS
    fvm stop srv && ((SECONDS - start < 20))
}

nested_virtualization() {
    if ! fvm doctor | grep -q '^ok    nested'; then
        echo "skipped: this host's KVM does not allow nested virtualization"
        return 0
    fi
    # KVM and binder inside the guest with --nested; no KVM without it.
    fvm run --nested --net none alpine -- sh -c \
        'test -c /dev/kvm && grep -q -w -e vmx -e svm /proc/cpuinfo &&
         mkdir -p /dev/binderfs && mount -t binder binder /dev/binderfs &&
         test -e /dev/binderfs/binder' &&
        ! fvm run --net none alpine -- test -e /dev/kvm
}

nothing_left_behind() {
    fvm rm -f --label e2e=1 >/dev/null
    sleep 1
    ! pgrep -x cloud-hyperviso && ! pgrep -f 'passt(\.avx2)? --foreground' && ! pgrep -x virtiofsd
}

check "doctor" fvm doctor
check "one-shot exit code and output" one_shot_exit_code
check "stdin reaches the guest" stdin_reaches_the_guest
check "missing command exits 127" missing_command_is_127
check "nat reaches the internet" nat_reaches_the_internet
check "nat refuses this machine" nat_refuses_this_machine
check "open reaches this machine" open_reaches_this_machine
check "8 runs at once" parallel_runs
check "templates restore with their own identity" templates_restore_correctly
check "out of memory leaves the agent alive" out_of_memory_leaves_the_agent
check "a detached VM keeps its disk" lifecycle_keeps_the_disk
check "copy in and out" copy_both_ways
check "diff sees changes" diff_sees_changes
check "published port" published_port
check "snapshot, restore and fork" snapshot_and_fork
check "shared folder, read-only" shared_folder
check "build an image" build_an_image
check "a daemon crash is survived" daemon_crash_is_survived
check "a lost network is reported" network_loss_is_reported
check "a systemd server boots and stops cleanly" systemd_server
check "nested virtualization" nested_virtualization
check "nothing left behind" nothing_left_behind

echo
echo "$PASSED passed, ${#FAILED[@]} failed"
[[ ${#FAILED[@]} == 0 ]]
