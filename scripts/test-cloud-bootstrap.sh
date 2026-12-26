#!/usr/bin/env bash
# Exercises apps/gateway/src/cloud/bootstrap.sh the way a machine runs it: the
# payload prepended as a quoted heredoc and the whole thing fed to `bash -s`,
# with a fake installer on PATH and no sudo. Then runs the run.sh it leaves
# behind against a local bare repository, twice, so a cold wake is covered too.
set -euo pipefail

here="$(cd "$(dirname "$0")/.." && pwd)"
script="$here/apps/gateway/src/cloud/bootstrap.sh"
root="$(mktemp -d)"
trap 'rm -rf "$root"' EXIT INT TERM
fake_bin="$root/bin"
mkdir -p "$fake_bin"

fail() { printf 'test-cloud-bootstrap: %s\n' "$*" >&2; exit 1; }

# curl serves the installer, which is what install.sh would be minus the
# download: an `exeora` that answers --version and records how it was run.
# As a credential helper it answers with a token that is not one, and records
# what it was asked and as whom, which is all the real one needs to be given.
# As the service it ends at once, or stays up for as long as a file says.
cat > "$root/installer.sh" <<'EOF_INSTALLER'
mkdir -p "$EXEORA_INSTALL_DIR"
{
  echo '#!/bin/sh'
  echo 'case "$1" in'
  echo "  --version) echo \"exeora $EXEORA_VERSION\" ;;"
  echo '  git-credential)'
  echo '    printf "%s\n" "$@" "token-file=${EXEORA_MACHINE_TOKEN_FILE:-}" "gateway=${EXEORA_GATEWAY_URL:-}" >> "$HOME/.exeora/credential-args"'
  echo '    [ "$4" = get ] && printf "username=x-access-token\npassword=ghs_fake\n"'
  echo '    exit 0 ;;'
  echo '  gh-shim)'
  echo '    printf "%s\n" "$@" "token-file=${EXEORA_MACHINE_TOKEN_FILE:-}" "gateway=${EXEORA_GATEWAY_URL:-}" > "$HOME/.exeora/gh-args"'
  echo '    exit 0 ;;'
  echo '  *) printf "%s\n" "$@" > "$HOME/.exeora/connect-args"'
  echo '    echo "$$" > "$HOME/.exeora/connect-pid"'
  echo '    while [ -e "$HOME/.exeora/stay" ]; do sleep 0.1; done ;;'
  echo 'esac'
} > "$EXEORA_INSTALL_DIR/exeora"
chmod +x "$EXEORA_INSTALL_DIR/exeora"
EOF_INSTALLER
cat > "$fake_bin/curl" <<EOF_CURL
#!/usr/bin/env sh
# The runtime socket is not here; a hold is a no-op, like on a laptop.
case "\$*" in *--unix-socket*) echo "\$*" >> "$root/hold-calls"; exit 0 ;; esac
echo "\$*" >> "$root/curl-calls"
cat "$root/installer.sh"
EOF_CURL
# git-lfs, as git runs it for `git lfs`: it records where it was asked to set
# itself up, which is all the real one needs to be told.
cat > "$fake_bin/git-lfs" <<EOF_LFS
#!/usr/bin/env sh
printf '%s %s\n' "\$(pwd)" "\$*" >> "$root/lfs-calls"
EOF_LFS
chmod +x "$fake_bin/git-lfs"
# No root here: the script has to keep going without memory limits.
printf '#!/usr/bin/env sh\nexit 1\n' > "$fake_bin/sudo"
chmod +x "$fake_bin/curl" "$fake_bin/sudo"

# The repository the machine clones, reached through the https URL the
# payload names: git rewrites it to the bare repository on disk.
origin="$root/origin.git"
seed="$root/seed"
git init -q --bare -b main "$origin"
git init -q -b main "$seed"
git -C "$seed" -c user.name=seed -c user.email=seed@example.test commit -q --allow-empty -m init
git -C "$seed" push -q "$origin" main
git -C "$seed" checkout -q -b feature/existing
git -C "$seed" -c user.name=seed -c user.email=seed@example.test commit -q --allow-empty -m existing
git -C "$seed" push -q "$origin" feature/existing
# A base with a character the gateway accepts and a plain allowlist would not.
git -C "$seed" push -q "$origin" feature/existing:refs/heads/hotfix+1
# A branch whose name ends like a shorter one: a pattern would take one for the other.
git -C "$seed" push -q "$origin" feature/existing:refs/heads/topic/new-short
existing_commit="$(git -C "$seed" rev-parse feature/existing)"

REPO_URL="https://example.test/widgets.git"
TOKEN="exm_abcdefghijklmnopqrstuv_0123456789abcdefghijklmnopqrstuvwxyzABCDEFG"

payload() {
  # $1 branch, $2 createBranchFrom ("" for none), $3 machine token,
  # $4 "public" for no credential, "helper" for a project connected to GitHub,
  # "both" for a payload the gateway never sends
  local from="" credential=',"credential":{"username":"x-access-token","secret":"ghp_test"}'
  [ -n "$2" ] && from=",\"createBranchFrom\":\"$2\""
  [ "${4:-}" = public ] && credential=""
  [ "${4:-}" = helper ] && credential=',"credentialHelper":{"projectId":"prj_test"}'
  [ "${4:-}" = both ] && credential="$credential"',"credentialHelper":{"projectId":"prj_test"}'
  # PAYLOAD_REPO_URL is the address to clone when it is not the usual one,
  # PAYLOAD_PREVIOUS a JSON array of the addresses the repository had before,
  # PAYLOAD_CLI_VERSION the release to install when it is not the usual one.
  local previous=""
  [ -n "${PAYLOAD_PREVIOUS:-}" ] && previous=",\"previousRepoUrls\":$PAYLOAD_PREVIOUS"
  cat <<EOF_PAYLOAD
{"gatewayUrl":"https://exeora.test","installUrl":"https://exeora.test/linux/install.sh","cliVersion":"${PAYLOAD_CLI_VERSION:-1.2.3}","machineToken":"$3","repoUrl":"${PAYLOAD_REPO_URL:-$REPO_URL}","branch":"$1"$from$credential$previous,"cliConfig":{"gatewayUrl":"https://exeora.test","deviceId":"dev_test","deviceName":"cloud-test","projects":[{"id":"prj_test","slug":"widgets","name":"Widgets","root":"/home/sprite/workspace"}],"workspaces":[],"workspaceRoot":"/home/sprite/workspaces"}}
EOF_PAYLOAD
}

# Runs the bootstrap exactly as the gateway sends it, in the machine's HOME.
bootstrap() {
  local home="$1" payload="$2"
  mkdir -p "$home"
  # The rewrite lives in the machine's global git config, where the
  # bootstrap's own `git config --global` lines land too.
  HOME="$home" git config --global "url.$origin.insteadOf" "$REPO_URL"
  {
    printf 'set -euo pipefail\numask 077\nmkdir -p "$HOME/.exeora"\n'
    printf 'cat > "$HOME/.exeora/payload.json" <<'"'"'__EXEORA_PAYLOAD__'"'"'\n'
    printf '%s\n' "$payload"
    printf '__EXEORA_PAYLOAD__\n'
    cat "$script"
  } | HOME="$home" PATH="$fake_bin:$PATH" bash -s
}

# What the service prints goes through a file. run.sh ends its refresher and
# not the `sleep 120` under it, and a caller that captures the output would
# wait for that sleep to let go of the pipe.
run_service() {
  local output status=0
  output="$(mktemp "$root/service.XXXXXX")"
  HOME="$1" PATH="$fake_bin:$PATH" bash "$1/.exeora/run.sh" > "$output" 2>&1 || status=$?
  cat "$output"
  return "$status"
}

# A new branch, created from the default branch.
home_a="$root/machine-a"
out="$(bootstrap "$home_a" "$(payload feature/new main "$TOKEN")")"
[ "$(printf '%s\n' "$out" | tail -n 1)" = "EXEORA_BOOTSTRAP_OK" ] || fail "no sentinel: $out"
[ "$(cat "$home_a/.config/exeora/machine-token")" = "$TOKEN" ] || fail "token not written"
[ "$(stat -c %a "$home_a/.config/exeora/machine-token")" = "600" ] || fail "token mode"
[ "$(stat -c %a "$home_a/.config/exeora/config.json")" = "600" ] || fail "config mode"
grep -q '"deviceId": "dev_test"' "$home_a/.config/exeora/config.json" || fail "config.json lacks the device"
[ ! -e "$home_a/.exeora/payload.json" ] || fail "payload left behind"
[ "$(cat "$home_a/.config/exeora/git-token")" = "ghp_test" ] || fail "git token not written"
helper="$(HOME="$home_a" git config --global credential.https://example.test.helper)"
[ "$helper" = "$home_a/.config/exeora/git-credential-helper" ] || fail "credential helper not wired: $helper"
[ "$(HOME="$home_a" "$home_a/.config/exeora/git-credential-helper" get)" = "$(printf 'username=x-access-token\npassword=ghp_test')" ] || fail "helper output"
[ "$(wc -l < "$root/curl-calls")" = "1" ] || fail "installer not fetched once"
# `gh` is the CLI, told where the machine token and the gateway are, since it
# runs under whatever an agent starts and not under the service.
[ -x "$home_a/.local/bin/gh" ] || fail "gh was not written"
[ "$(stat -c %a "$home_a/.local/bin/gh")" = "755" ] || fail "gh mode"
(cd / && env -i HOME="$home_a" PATH="/usr/bin:/bin" "$home_a/.local/bin/gh" pr list --author @me)
[ "$(cat "$home_a/.exeora/gh-args")" = "$(printf 'gh-shim\n--\npr\nlist\n--author\n@me\ntoken-file=%s\ngateway=https://exeora.test' "$home_a/.config/exeora/machine-token")" ] || fail "gh did not reach the CLI as it was called: $(cat "$home_a/.exeora/gh-args")"

# Bootstrapping again is a no-op that still ends well and installs nothing.
out="$(bootstrap "$home_a" "$(payload feature/new main "$TOKEN")")"
[ "$(printf '%s\n' "$out" | tail -n 1)" = "EXEORA_BOOTSTRAP_OK" ] || fail "second bootstrap failed"
[ "$(wc -l < "$root/curl-calls")" = "1" ] || fail "installer fetched again"

run_service "$home_a"
[ -d "$home_a/workspace/.git" ] || fail "no clone"
[ "$(git -C "$home_a/workspace" branch --show-current)" = "feature/new" ] || fail "wrong branch"
[ "$(git -C "$home_a/workspace" config branch.feature/new.remote)" = "origin" ] || fail "branch not tracking origin"
[ "$(git -C "$home_a/workspace" config branch.feature/new.merge)" = "refs/heads/feature/new" ] || fail "branch merge ref"
[ "$(git -C "$home_a/workspace" rev-parse HEAD)" = "$(git -C "$seed" rev-parse main)" ] || fail "not started from main"
git -C "$origin" show-ref --quiet refs/heads/feature/new && fail "the new branch was pushed"
grep -qx -- '--cloud' "$home_a/.exeora/connect-args" || fail "connect --cloud not run"
# The checkout was given the hook that pushes what it keeps in LFS.
grep -qx -- "$home_a/workspace install" "$root/lfs-calls" || fail "git-lfs was not set up in the checkout: $(cat "$root/lfs-calls" 2>/dev/null)"
grep -q "tasks/exeora-setup" "$root/hold-calls" || fail "the machine was not held awake for the clone"
# The refresher, a subshell of run.sh, did not outlive it.
if pgrep -f "$home_a/.exeora/run.sh" >/dev/null 2>&1; then fail "hold refresher left running"; fi

# A cold wake runs run.sh again: no second clone, the checkout is kept.
touch "$home_a/workspace/marker"
run_service "$home_a"
[ -e "$home_a/workspace/marker" ] || fail "re-cloned on the second run"

# A retry after the credential was removed takes the old one out, including
# a staging file an earlier run left when it failed past writing it.
printf 'ghp_stale\n' > "$home_a/.config/exeora/git-token.tmp"
bootstrap "$home_a" "$(payload feature/new main "$TOKEN" public)" >/dev/null
[ ! -e "$home_a/.config/exeora/git-token" ] || fail "stale git token kept"
[ ! -e "$home_a/.config/exeora/git-token.tmp" ] || fail "stale staging file kept"
[ ! -e "$home_a/.config/exeora/git-credential-helper" ] || fail "stale helper kept"
if HOME="$home_a" git config --global credential.https://example.test.helper >/dev/null 2>&1; then
  fail "stale helper still configured"
fi

# A project connected to GitHub keeps no token on the machine: git is wired
# to the CLI, which is told the project and finds the machine token itself,
# with none of the service's environment around it.
home_k="$root/machine-k"
out="$(bootstrap "$home_k" "$(payload feature/new main "$TOKEN" helper)")"
[ "$(printf '%s\n' "$out" | tail -n 1)" = "EXEORA_BOOTSTRAP_OK" ] || fail "no sentinel with a helper: $out"
[ ! -e "$home_k/.config/exeora/git-token" ] || fail "a token was written beside the helper"
helper="$(HOME="$home_k" git config --global credential.https://example.test.helper)"
[ "$helper" = "$home_k/.config/exeora/git-credential-helper" ] || fail "exeora helper not wired: $helper"
[ "$(stat -c %a "$home_k/.config/exeora/git-credential-helper")" = "700" ] || fail "helper mode"
asked="$(printf 'protocol=https\nhost=example.test\n\n' | env -u EXEORA_MACHINE_TOKEN_FILE -u EXEORA_GATEWAY_URL HOME="$home_k" "$home_k/.config/exeora/git-credential-helper" get)"
[ "$asked" = "$(printf 'username=x-access-token\npassword=ghs_fake')" ] || fail "exeora helper output: $asked"
[ "$(tail -n 6 "$home_k/.exeora/credential-args")" = "$(printf 'git-credential\n--project\nprj_test\nget\ntoken-file=%s\ngateway=https://exeora.test' "$home_k/.config/exeora/machine-token")" ] \
  || fail "exeora helper was not run as the machine: $(cat "$home_k/.exeora/credential-args")"
# Git itself reaches it, and gets the credential, for the repository's host.
got="$(printf 'protocol=https\nhost=example.test\n\n' | HOME="$home_k" PATH="$fake_bin:$PATH" GIT_CONFIG_NOSYSTEM=1 GIT_TERMINAL_PROMPT=0 git credential fill)"
printf '%s\n' "$got" | grep -qx 'password=ghs_fake' || fail "git did not get the credential from the helper: $got"
run_service "$home_k"
[ "$(git -C "$home_k/workspace" branch --show-current)" = "feature/new" ] || fail "no checkout on a machine with a helper"

# A machine that had a token and is retried once the project is connected
# ends with the helper and without the token; one that is retried after the
# connection was lost ends with neither.
bootstrap "$home_a" "$(payload feature/new main "$TOKEN")" >/dev/null
bootstrap "$home_a" "$(payload feature/new main "$TOKEN" helper)" >/dev/null
[ ! -e "$home_a/.config/exeora/git-token" ] || fail "the stored token outlived the connection"
grep -q 'git-credential --project' "$home_a/.config/exeora/git-credential-helper" || fail "the token helper was not replaced"
bootstrap "$home_a" "$(payload feature/new main "$TOKEN" public)" >/dev/null
[ ! -e "$home_a/.config/exeora/git-credential-helper" ] || fail "the exeora helper outlived the connection"
[ ! -e "$home_a/.exeora/fields/credentialProject" ] || fail "the project of a helper that is gone was kept"

# A token and a helper together is a payload the gateway never sends.
home_l="$root/machine-l"
if bootstrap "$home_l" "$(payload main "" "$TOKEN" both)" >/dev/null 2>&1; then
  fail "a payload with a token and a helper was accepted"
fi

# A repository that was renamed is the same repository at another address. A
# machine that is set up again holds a checkout of the old one, and follows it
# when the gateway says that is where the repository used to be.
RENAMED_URL="https://example.test/Gadgets.git"
home_m="$root/machine-m"
bootstrap "$home_m" "$(payload feature/existing "" "$TOKEN")" >/dev/null
run_service "$home_m"
[ "$(git -C "$home_m/workspace" config --get remote.origin.url)" = "$REPO_URL" ] || fail "cloned from an unexpected address"
touch "$home_m/workspace/kept"
HOME="$home_m" git config --global "url.$origin.insteadOf" "$RENAMED_URL"
# Told the new address and not that it is the same repository, it refuses,
# as it does any checkout of another repository.
bootstrap "$home_m" "$(PAYLOAD_REPO_URL="$RENAMED_URL" payload feature/existing "" "$TOKEN")" >/dev/null
if out="$(run_service "$home_m" 2>&1)"; then fail "a checkout of another repository was accepted"; fi
printf '%s\n' "$out" | grep -q "holds another repository" || fail "no reason for refusing another repository: $out"
[ "$(git -C "$home_m/workspace" config --get remote.origin.url)" = "$REPO_URL" ] || fail "the origin of a refused checkout was changed"
# Nor is it let through by an earlier address that is some other repository's.
bootstrap "$home_m" "$(PAYLOAD_REPO_URL="$RENAMED_URL" PAYLOAD_PREVIOUS='["https://example.test/unrelated.git","https://elsewhere.test/widgets.git"]' payload feature/existing "" "$TOKEN")" >/dev/null
if run_service "$home_m" >/dev/null 2>&1; then fail "an unrelated earlier address let another repository through"; fi
# Told both, it follows: the same checkout, pointed at the new address. The
# earlier address is recognised however it was written.
bootstrap "$home_m" "$(PAYLOAD_REPO_URL="$RENAMED_URL" PAYLOAD_PREVIOUS='["https://example.test/older-name.git","https://Example.test/widgets"]' payload feature/existing "" "$TOKEN")" >/dev/null
[ "$(cat "$home_m/.exeora/fields/previousRepoUrls")" = "$(printf 'https://example.test/older-name.git\nhttps://Example.test/widgets')" ] || fail "earlier addresses not written one per line"
run_service "$home_m"
[ "$(git -C "$home_m/workspace" config --get remote.origin.url)" = "$RENAMED_URL" ] || fail "the origin did not follow the rename"
[ -e "$home_m/workspace/kept" ] || fail "re-cloned over a rename"
[ "$(git -C "$home_m/workspace" rev-parse HEAD)" = "$existing_commit" ] || fail "the checkout changed over a rename"
# And again, now that the origin is the address it was given: nothing to do.
run_service "$home_m"
[ "$(git -C "$home_m/workspace" config --get remote.origin.url)" = "$RENAMED_URL" ] || fail "the origin changed on the run after a rename"
# The same address written another way was never another repository.
HOME="$home_m" git config --global "url.$origin.insteadOf" "https://example.test/gadgets"
bootstrap "$home_m" "$(PAYLOAD_REPO_URL="https://example.test/gadgets" payload feature/existing "" "$TOKEN")" >/dev/null
run_service "$home_m"
# An earlier address that is not a plain https one is refused with the payload.
home_n="$root/machine-n"
if bootstrap "$home_n" "$(PAYLOAD_PREVIOUS='["git@example.test:widgets.git"]' payload main "" "$TOKEN")" >/dev/null 2>&1; then
  fail "an earlier address that is not https was accepted"
fi

# A branch the remote already has is checked out as it is.
home_b="$root/machine-b"
bootstrap "$home_b" "$(payload feature/existing "" "$TOKEN")" >/dev/null
run_service "$home_b"
[ "$(git -C "$home_b/workspace" branch --show-current)" = "feature/existing" ] || fail "existing branch not checked out"
[ "$(git -C "$home_b/workspace" rev-parse HEAD)" = "$existing_commit" ] || fail "existing branch at the wrong commit"

# A branch created from another ref starts there, even when an earlier run
# got as far as the clone and no further.
home_c="$root/machine-c"
bootstrap "$home_c" "$(payload feature/from-existing hotfix+1 "$TOKEN")" >/dev/null
HOME="$home_c" git clone -q "$REPO_URL" "$home_c/workspace"
run_service "$home_c"
[ "$(git -C "$home_c/workspace" branch --show-current)" = "feature/from-existing" ] || fail "interrupted checkout not finished"
[ "$(git -C "$home_c/workspace" rev-parse HEAD)" = "$existing_commit" ] || fail "createBranchFrom ignored"
[ -f "$home_c/workspace/.git/exeora-checkout-ready" ] || fail "no checkout marker"

# A base the repository does not have fails the bootstrap for good, in words
# the gateway can pass on; a commit id is left for run.sh to resolve.
home_e="$root/machine-e"
if out="$(bootstrap "$home_e" "$(payload feature/orphan nope "$TOKEN")" 2>&1)"; then
  fail "a base the remote lacks was accepted"
fi
printf '%s\n' "$out" | grep -q "EXEORA_BOOTSTRAP_FATAL The base nope" || fail "no fatal reason for a missing base: $out"
home_f="$root/machine-f"
bootstrap "$home_f" "$(payload feature/by-commit "$existing_commit" "$TOKEN")" >/dev/null
run_service "$home_f"
[ "$(git -C "$home_f/workspace" rev-parse HEAD)" = "$existing_commit" ] || fail "commit base ignored"
# A base that vanished between bootstrap and the first run stops the run.
home_g="$root/machine-g"
bootstrap "$home_g" "$(payload feature/late-base feature/existing "$TOKEN")" >/dev/null
printf 'vanished\n' > "$home_g/.exeora/fields/createBranchFrom"
if run_service "$home_g" >/dev/null 2>&1; then fail "a vanished base was substituted"; fi
[ ! -f "$home_g/workspace/.git/exeora-checkout-ready" ] || fail "checkout marked ready on a missing base"

# A branch the remote already has needs no base, even one that is gone.
home_h="$root/machine-h"
bootstrap "$home_h" "$(payload feature/existing gone-base "$TOKEN")" >/dev/null
run_service "$home_h"
[ "$(git -C "$home_h/workspace" rev-parse HEAD)" = "$existing_commit" ] || fail "existing branch refused over its unused base"

# `new-short` is new although `topic/new-short` exists: created from the default branch.
home_i="$root/machine-i"
bootstrap "$home_i" "$(payload new-short main "$TOKEN")" >/dev/null
run_service "$home_i"
[ "$(git -C "$home_i/workspace" branch --show-current)" = "new-short" ] || fail "new-short not checked out"
[ "$(git -C "$home_i/workspace" rev-parse HEAD)" = "$(git -C "$seed" rev-parse main)" ] || fail "new-short taken for topic/new-short"

# The main machine's branch is the project's default, and it has to exist.
home_j="$root/machine-j"
if out="$(bootstrap "$home_j" "$(payload nope "" "$TOKEN")" 2>&1)"; then
  fail "a default branch the remote lacks was accepted"
fi
printf '%s\n' "$out" | grep -q "EXEORA_BOOTSTRAP_FATAL The branch nope" || fail "no fatal reason for a missing default branch: $out"

# A CLI from before `gh` was signed in has no such command: no `gh` is written
# for it, and one that a newer release left behind is taken away.
home_k="$root/machine-k"
PAYLOAD_CLI_VERSION=0.18.1 bootstrap "$home_k" "$(PAYLOAD_CLI_VERSION=0.18.1 payload main "" "$TOKEN")" >/dev/null
[ ! -e "$home_k/.local/bin/gh" ] || fail "gh written for a CLI that cannot sign it in"
bootstrap "$home_k" "$(payload main "" "$TOKEN")" >/dev/null
[ -x "$home_k/.local/bin/gh" ] || fail "gh not written once the CLI can sign it in"
PAYLOAD_CLI_VERSION=0.18.1 bootstrap "$home_k" "$(PAYLOAD_CLI_VERSION=0.18.1 payload main "" "$TOKEN")" >/dev/null
[ ! -e "$home_k/.local/bin/gh" ] || fail "gh left behind for a CLI that cannot sign it in"
# A `gh` somebody put there themselves is theirs, and stays.
printf '#!/bin/sh\necho mine\n' > "$home_k/.local/bin/gh"
PAYLOAD_CLI_VERSION=0.18.1 bootstrap "$home_k" "$(PAYLOAD_CLI_VERSION=0.18.1 payload main "" "$TOKEN")" >/dev/null
[ "$(cat "$home_k/.local/bin/gh")" = "$(printf '#!/bin/sh\necho mine')" ] || fail "somebody's own gh was removed"

# A checkout that is ready does not wait for the git host: the CLI starts and
# the fetch runs beside it. Here the CLI stays up, and git reaches the
# repository through a script, so that a host can be one that never answers.
home_o="$root/machine-o"
ws="$home_o/workspace"
bootstrap "$home_o" "$(payload feature/existing "" "$TOKEN")" >/dev/null
run_service "$home_o"
[ "$(cat "$home_o/.exeora/origin-fetch")" = "done" ] || fail "a first start did not say that its fetch is done"
until_true() { # what it waits for, then the command
  local what="$1"
  shift
  for _ in $(seq 100); do
    if "$@"; then return 0; fi
    sleep 0.1
  done
  fail "$what: $(cat "$home_o/log" 2>/dev/null)"
}
said() { [ "$(cat "$home_o/.exeora/origin-fetch")" = "$1" ]; }
gone() { ! kill -0 "$1" 2>/dev/null; }
hosts() { [ "$(wc -l < "$root/host-pids")" = "$1" ]; }
no_locks() { [ -z "$(find "$ws/.git" -name '*.lock')" ]; }
# The CLI, and nothing else of the service: no fetch and nobody watching one.
alone() { [ "$(pgrep -f "$home_o/.exeora/run.sh|$root/host-" | wc -l)" = 0 ]; }
wake() {
  rm -f "$home_o/.exeora/connect-pid"
  : > "$root/host-pids"
  touch "$home_o/.exeora/stay"
  HOME="$home_o" PATH="$fake_bin:$PATH" bash "$home_o/.exeora/run.sh" > "$home_o/log" 2>&1 &
  service=$!
  until_true "the CLI waited for the git host" test -s "$home_o/.exeora/connect-pid"
  [ "$(cat "$home_o/.exeora/connect-pid")" = "$service" ] || fail "the CLI did not keep the pid of the service"
}
rest() {
  rm -f "$home_o/.exeora/stay"
  wait "$service" || true
  until_true "something outlived the service" alone
  [ ! -e "$home_o/.exeora/origin-fetch.err" ] || fail "what git said was left behind"
}
cat > "$root/host-silent" <<EOF_HOST
#!/bin/sh
echo "\$\$" >> "$root/host-pids"
exec sleep 300
EOF_HOST
# Sends the start of a pack and then nothing.
cat > "$root/host-halfway" <<EOF_HOST
#!/bin/sh
echo "\$\$" >> "$root/host-pids"
git-upload-pack "\$@" | { head -c 2000000; exec sleep 300; }
EOF_HOST
chmod +x "$root/host-silent" "$root/host-halfway"

# What the wake moves, and what it does not. A branch deleted there goes too.
git -C "$seed" push -q "$origin" main:refs/heads/short-lived
HOME="$home_o" git -C "$ws" fetch -q origin
git -C "$seed" push -q "$origin" :refs/heads/short-lived
git -C "$seed" checkout -q feature/existing
head -c 4000000 /dev/urandom > "$seed/large"
git -C "$seed" add large
git -C "$seed" -c user.name=seed -c user.email=seed@example.test commit -q -m newer
git -C "$seed" push -q "$origin" feature/existing
newer="$(git -C "$seed" rev-parse HEAD)"
echo mine > "$ws/uncommitted"
echo theirs > "$ws/.git/FETCH_HEAD"

# A host that never answers: the CLI is up, and who asks is told that
# `origin/*` is still what it was.
git -C "$ws" config remote.origin.uploadpack "$root/host-silent"
wake
until_true "the fetch did not start" hosts 1
said running || fail "a fetch that goes on was not called that"
grep -q "origin/\* may be behind" "$home_o/log" || fail "the log does not say that the fetch goes on"
[ "$(git -C "$ws" rev-parse origin/feature/existing)" = "$existing_commit" ] || fail "a silent host moved origin"
# The service is told to end, by its pid alone: the fetch ends with it.
kill -TERM "$service"
wait "$service" 2>/dev/null || true
until_true "the fetch outlived the service" gone "$(cat "$root/host-pids")"
until_true "something outlived the service" alone
no_locks || fail "a lock was left by a stopped fetch"
# Or it dies without a word.
wake
until_true "the fetch did not start" hosts 1
kill -KILL "$service"
wait "$service" 2>/dev/null || true
until_true "the fetch outlived a killed service" gone "$(cat "$root/host-pids")"
until_true "something outlived a killed service" alone

# The fetch has a limit of its own, and ends there with the CLI still up. The
# part of a pack it had received goes with it, and nobody else's does.
[ "$(sed -n 's/^FETCH_LIMIT=//p' "$home_o/.exeora/run.sh")" -lt 300 ] || fail "the fetch can outlast the hold of five minutes"
sed -i 's/^FETCH_LIMIT=.*/FETCH_LIMIT=4/' "$home_o/.exeora/run.sh"
git -C "$ws" config remote.origin.uploadpack "$root/host-halfway"
git -C "$ws" config fetch.unpackLimit 1
touch "$ws/.git/objects/pack/tmp_pack_other"
held="$(wc -l < "$root/hold-calls")"
wake
partial() { [ "$(find "$ws/.git/objects/pack" -name 'tmp_pack_*' | wc -l)" = "$1" ]; }
until_true "no pack was on its way" partial 2
until_true "the fetch went past its limit" said failed
partial 1 || fail "part of a pack was left behind"
[ -e "$ws/.git/objects/pack/tmp_pack_other" ] || fail "somebody else's pack was removed"
until_true "the fetch was still there after its limit" alone
gone "$service" && fail "the CLI ended with the fetch"
grep -q "fetch failed, continuing with the local checkout" "$home_o/log" || fail "the log does not say that the fetch failed"
no_locks || fail "a lock was left by a fetch past its limit"
rest
rm "$ws/.git/objects/pack/tmp_pack_other"

# Somebody else's fetch comes first, whether it was there before or came
# later: two at once end with one of them refused. This stands in for theirs.
git -C "$ws" config remote.origin.uploadpack "$root/host-silent"
printf '#!/bin/sh\nwhile :; do sleep 0.1; done\n' > "$root/git-remote-https"
chmod +x "$root/git-remote-https"
sed -i 's/^FETCH_LIMIT=.*/FETCH_LIMIT=60/' "$home_o/.exeora/run.sh"
(cd "$ws" && exec "$root/git-remote-https") &
theirs=$!
wake
sleep 1
hosts 0 || fail "a fetch started beside somebody else's"
said running || fail "a fetch that waits was not called running"
kill "$theirs"
until_true "the fetch did not start after somebody else's" hosts 1
(cd "$ws" && exec "$root/git-remote-https") &
theirs=$!
until_true "the fetch did not give way" gone "$(cat "$root/host-pids")"
hosts 1 || fail "a fetch started again beside somebody else's"
git -C "$ws" config --unset remote.origin.uploadpack
kill "$theirs"

# And then it does what the fetch of a wake always did, to `origin/*` alone.
until_true "the fetch did not end" said "done"
[ "$(git -C "$ws" rev-parse origin/feature/existing)" = "$newer" ] || fail "origin was not brought up to date"
git -C "$ws" show-ref --quiet refs/remotes/origin/short-lived && fail "a branch deleted on the remote was kept"
[ "$(git -C "$ws" rev-parse HEAD)" = "$existing_commit" ] || fail "the fetch moved the checkout"
[ "$(git -C "$ws" branch --show-current)" = "feature/existing" ] || fail "the fetch changed the branch"
[ "$(cat "$ws/uncommitted")" = mine ] || fail "the fetch touched the files"
[ "$(cat "$ws/.git/FETCH_HEAD")" = theirs ] || fail "the fetch wrote over the FETCH_HEAD of somebody else"
until_true "something of the fetch stayed" alone
gone "$service" && fail "the CLI ended with the fetch"
# One hold as each wake begins and one as the CLI takes over, as ever.
[ "$(wc -l < "$root/hold-calls")" = "$((held + 4))" ] || fail "a fetch beside the CLI held the machine for longer"
rest

# After an error of the network it is tried again, three times in all, before it
# is called failed. The host counts how often it was asked and drops the first.
cat > "$root/host-refuses" <<EOF_HOST
#!/bin/sh
echo "\$\$" >> "$root/host-pids"
if [ "\$(wc -l < "$root/host-pids")" -le "\$(cat "$root/refusals")" ]; then
  cat "$root/refusal" >&2
  exit 1
fi
exec git-upload-pack "\$@"
EOF_HOST
chmod +x "$root/host-refuses"
git -C "$ws" config remote.origin.uploadpack "$root/host-refuses"
echo "fatal: unable to access: Connection reset by peer" > "$root/refusal"
echo 2 > "$root/refusals"
wake
until_true "a fetch that was refused twice was given up" said "done"
hosts 3 || fail "a refused fetch was not tried three times: $(wc -l < "$root/host-pids")"
rest
echo 9 > "$root/refusals"
wake
until_true "a fetch that is always refused was not called failed" said failed
hosts 3 || fail "a fetch that is always refused was tried $(wc -l < "$root/host-pids") times"
until_true "something of a refused fetch stayed" alone
gone "$service" && fail "the CLI ended with a refused fetch"
rest
# What is not known to pass by itself is not tried again.
echo "fatal: something else" > "$root/refusal"
wake
until_true "a fetch that failed for good was not called failed" said failed
hosts 1 || fail "a fetch that failed for good was tried again"
rest
git -C "$ws" config --unset remote.origin.uploadpack

# A login that is refused is sent once: a host may shut out who insists. This
# one refuses every login and counts those it was sent.
cat > "$root/login-host.mjs" <<'EOF_HOST'
import { appendFileSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
const root = process.argv[2];
const server = createServer((request, response) => {
  if (request.headers.authorization) appendFileSync(`${root}/logins`, "one\n");
  response.writeHead(401, { "WWW-Authenticate": 'Basic realm="git"' }).end();
});
server.listen(0, "127.0.0.1", () => writeFileSync(`${root}/login-port`, `${server.address().port}`));
EOF_HOST
: > "$root/logins"
node "$root/login-host.mjs" "$root" &
login_host=$!
until_true "the host for the login did not start" test -s "$root/login-port"
login="http://127.0.0.1:$(cat "$root/login-port")/"
HOME="$home_o" git config --global --unset "url.$origin.insteadOf"
HOME="$home_o" git config --global "url.$login.insteadOf" "$REPO_URL"
git -C "$ws" config credential.helper '!printf "username=a\npassword=b\n" #'
wake
until_true "a refused login was not called failed" said failed
[ "$(wc -l < "$root/logins")" = 1 ] || fail "a refused login was sent $(wc -l < "$root/logins") times"
rest
kill "$login_host"
HOME="$home_o" git config --global --unset "url.$login.insteadOf"
HOME="$home_o" git config --global "url.$origin.insteadOf" "$REPO_URL"
git -C "$ws" config --unset credential.helper

# Stopped while it writes the refs of many branches, git is left to finish them
# and leaves no lock: one would make every later fetch of that branch fail. So
# many that they take longer than noticing somebody else's fetch, which stops
# this one, and time enough to finish them on a slow machine.
for number in $(seq 12000); do echo "create refs/heads/many/$number $existing_commit"; done \
  | git -C "$origin" update-ref --stdin
sed -i 's/{1\.\.25}/{1..150}/' "$home_o/.exeora/run.sh"
many="$ws/.git/refs/remotes/origin/many"
for round in 1 2 3; do
  git -C "$ws" for-each-ref --format='delete %(refname)' refs/remotes/origin/many | git -C "$ws" update-ref --stdin
  rm -rf "$many"
  wake
  limit=$((SECONDS + 20))
  until [ -d "$many" ]; do
    [ "$SECONDS" -lt "$limit" ] || fail "the branches did not arrive"
  done
  (cd "$ws" && exec "$root/git-remote-https") &
  theirs=$!
  sleep 0.3
  rm -f "$home_o/.exeora/stay"
  wait "$service" || true
  kill "$theirs"
  until_true "something outlived the service" alone
  [ ! -e "$home_o/.exeora/origin-fetch.err" ] || fail "what git said was left behind by a stopped fetch"
  no_locks || fail "round $round left a lock: $(find "$ws/.git" -name '*.lock' | head -3)"
  [ "$(find "$many" -type f | wc -l)" = 12000 ] || fail "round $round: git was stopped while it wrote refs"
done
HOME="$home_o" git -C "$ws" fetch -q origin || fail "a fetch did not work after the stopped ones"

# A word that cannot be written is not left as an earlier start wrote it.
mkdir "$home_o/.exeora/origin-fetch.tmp"
run_service "$home_o" >/dev/null 2>&1
[ ! -e "$home_o/.exeora/origin-fetch" ] || fail "the word of an earlier start was kept: $(cat "$home_o/.exeora/origin-fetch")"
until_true "something outlived the service" alone
rmdir "$home_o/.exeora/origin-fetch.tmp"

# A checkout that is not ready still waits, and does not start without it.
rm "$ws/.git/exeora-checkout-ready" "$home_o/.exeora/connect-args"
git -C "$ws" config remote.origin.uploadpack false
if run_service "$home_o" >/dev/null 2>&1; then fail "a checkout that is not ready started without its fetch"; fi
[ ! -e "$home_o/.exeora/connect-args" ] || fail "the CLI ran in a checkout that is not ready"

# A payload that fails validation writes nothing and exits with node's code.
home_d="$root/machine-d"
if bootstrap "$home_d" "$(payload main "" "not-a-token")" >/dev/null 2>&1; then
  fail "an invalid payload was accepted"
fi
[ ! -e "$home_d/.config/exeora/machine-token" ] || fail "token written from an invalid payload"
[ ! -e "$home_d/.exeora/run.sh" ] || fail "run.sh written from an invalid payload"

# What was still being stopped is given a moment, so that nothing writes here
# while it is removed.
for _ in $(seq 50); do
  pgrep -f "$root/machine-.*/run.sh" >/dev/null || break
  sleep 0.1
done

echo "cloud bootstrap: ok"
