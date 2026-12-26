# Exeora Cloud bootstrap.
#
# Runs once inside a fresh machine as the `sprite` user, fed to `bash -s` by
# the gateway with the payload already written to $HOME/.exeora/payload.json
# by the lines the gateway prepends. Installs the CLI, writes its config and
# the machine token, sets up git credentials, and leaves run.sh behind for the
# service the gateway registers next. Every step checks before it changes
# anything, so running it again after a failure is safe.
set -euo pipefail
set +x
umask 077

PAYLOAD="$HOME/.exeora/payload.json"
FIELDS="$HOME/.exeora/fields"
CONF="$HOME/.config/exeora"
BIN="$HOME/.local/bin"

log() { printf 'bootstrap: %s\n' "$*"; }
fail() { printf 'bootstrap: error: %s\n' "$*" >&2; exit 1; }

command -v node >/dev/null 2>&1 || fail "node is not installed on this machine"
command -v git >/dev/null 2>&1 || fail "git is not installed on this machine"
command -v curl >/dev/null 2>&1 || fail "curl is not installed on this machine"
[ -f "$PAYLOAD" ] || fail "no payload at $PAYLOAD"

# The payload is parsed once, by node, which validates every field and leaves
# one file per value for the shell to read. Nothing here ever expands a value
# from the payload on a command line.
# Staging files of an earlier run that failed past this point would otherwise
# be taken for this payload's: a token since removed, installed once more.
rm -rf "$FIELDS"
rm -f "$CONF/machine-token.tmp" "$CONF/config.json.tmp" "$CONF/git-token.tmp"
mkdir -p "$FIELDS" "$CONF" "$BIN" "$HOME/.exeora"
node - "$PAYLOAD" "$FIELDS" "$CONF" <<'__EXEORA_NODE__'
const [payloadPath, fields, conf] = process.argv.slice(2);
const fs = require("node:fs");
const path = require("node:path");
const payload = JSON.parse(fs.readFileSync(payloadPath, "utf8"));
const need = (name, ok) => {
  if (!ok) {
    console.error(`bootstrap: error: invalid payload field ${name}`);
    process.exit(3);
  }
};
const isId = (value) => typeof value === "string" && /^[A-Za-z0-9_-]{1,128}$/.test(value);
const isUrl = (value) => typeof value === "string" && /^https?:\/\/\S+$/.test(value);
need("gatewayUrl", isUrl(payload.gatewayUrl));
need("installUrl", isUrl(payload.installUrl));
need("repoUrl", typeof payload.repoUrl === "string" && /^https:\/\/\S+$/.test(payload.repoUrl));
need("machineToken", typeof payload.machineToken === "string" && /^exm_[A-Za-z0-9]+_[A-Za-z0-9_-]{16,}$/.test(payload.machineToken));
const isRef = (value) => typeof value === "string" && value.length > 0 && value.length < 256 && !/[\s~^:?*\[\\\x7f]|\.\.|^-|\/$|@\{/.test(value);
need("branch", isRef(payload.branch));
need("createBranchFrom", payload.createBranchFrom === undefined || isRef(payload.createBranchFrom));
need("cliVersion", typeof payload.cliVersion === "string" && /^\d+\.\d+\.\d+(-[A-Za-z0-9.-]+)?$/.test(payload.cliVersion));
need("cliConfig", payload.cliConfig && isId(payload.cliConfig.deviceId) && Array.isArray(payload.cliConfig.projects));
const write = (name, value) => fs.writeFileSync(path.join(fields, name), String(value), { mode: 0o600 });
write("gatewayUrl", payload.gatewayUrl);
write("installUrl", payload.installUrl);
write("repoUrl", payload.repoUrl);
write("branch", payload.branch);
write("createBranchFrom", payload.createBranchFrom ?? "");
write("cliVersion", payload.cliVersion);
write("gitHost", new URL(payload.repoUrl).host);
// The first release that signs gh in. An older CLI has no such command, and
// a `gh` that called it would be one that never runs.
const [major, minor] = payload.cliVersion.split(".").map((part) => Number.parseInt(part, 10));
write("ghShim", major > 0 || minor >= 19 ? "yes" : "no");
fs.writeFileSync(path.join(conf, "machine-token.tmp"), `${payload.machineToken}\n`, { mode: 0o600 });
fs.writeFileSync(path.join(conf, "config.json.tmp"), `${JSON.stringify(payload.cliConfig, null, 2)}\n`, { mode: 0o600 });
if (payload.credential) {
  need("credential", typeof payload.credential.username === "string" && /^[^\s:@/]{1,200}$/.test(payload.credential.username) && typeof payload.credential.secret === "string" && payload.credential.secret.length > 0);
  write("gitUsername", payload.credential.username);
  fs.writeFileSync(path.join(conf, "git-token.tmp"), `${payload.credential.secret}\n`, { mode: 0o600 });
}
// Addresses the repository had before. One per line, for run.sh to look its
// checkout's origin up in, so none of them may hold a line break.
need("previousRepoUrls", payload.previousRepoUrls === undefined || (Array.isArray(payload.previousRepoUrls) && payload.previousRepoUrls.length <= 50 && payload.previousRepoUrls.every((value) => typeof value === "string" && /^https:\/\/\S+$/.test(value))));
write("previousRepoUrls", (payload.previousRepoUrls ?? []).map((value) => `${value}\n`).join(""));
if (payload.credentialHelper) {
  need("credentialHelper", !payload.credential && isId(payload.credentialHelper.projectId));
  write("credentialProject", payload.credentialHelper.projectId);
}
__EXEORA_NODE__
field() { cat "$FIELDS/$1"; }

# The CLI, pinned to the version the gateway announces, through the same
# installer a laptop uses. Skipped when that exact version is already here.
WANT="$(field cliVersion)"
have() { "$BIN/exeora" --version 2>/dev/null | grep -Fq "$WANT"; }
if ! have; then
  log "installing exeora $WANT"
  curl -fsSL --proto '=https' --tlsv1.2 "$(field installUrl)" | EXEORA_VERSION="$WANT" EXEORA_INSTALL_DIR="$BIN" sh
fi
have || fail "the CLI did not install"

# Config and token into place, each in one rename so the CLI never reads a
# half-written file. The lock is the CLI's own, meaningless on a new machine.
mv -f "$CONF/machine-token.tmp" "$CONF/machine-token"
mv -f "$CONF/config.json.tmp" "$CONF/config.json"
rm -f "$CONF/config.json.lock"

# Git credentials for a private repository: a helper that reads two files
# outside the checkout, wired to the repository's host and nothing else. A
# payload without one is also how a credential that was removed reaches a
# retried machine, so what an earlier run left is taken out again.
if [ ! -f "$CONF/git-token.tmp" ]; then
  rm -f "$CONF/git-token" "$CONF/git-username" "$CONF/git-credential-helper"
  git config --global --unset-all "credential.https://$(field gitHost).helper" 2>/dev/null || true
fi
# A project connected to GitHub keeps no token here at all: the helper is the
# CLI, which asks the gateway for one that lasts an hour each time git wants
# it. It runs under git, from this script and from whatever an agent starts,
# and neither has the service's environment, so the helper names the machine
# token and the gateway itself. Registered here, after the CLI is installed
# and the token is in place, since the first `git ls-remote` below uses it.
if [ ! -f "$CONF/git-token.tmp" ] && [ -f "$FIELDS/credentialProject" ]; then
  cat > "$CONF/git-credential-helper" <<'__EXEORA_HELPER__'
#!/bin/sh
export EXEORA_MACHINE_TOKEN_FILE="${EXEORA_MACHINE_TOKEN_FILE:-$HOME/.config/exeora/machine-token}"
export EXEORA_GATEWAY_URL="${EXEORA_GATEWAY_URL:-$(cat "$HOME/.exeora/fields/gatewayUrl")}"
exec "$HOME/.local/bin/exeora" git-credential --project "$(cat "$HOME/.exeora/fields/credentialProject")" "$@"
__EXEORA_HELPER__
  chmod 700 "$CONF/git-credential-helper"
  git config --global "credential.https://$(field gitHost).helper" "$CONF/git-credential-helper"
  git config --global credential.useHttpPath false
fi
if [ -f "$CONF/git-token.tmp" ]; then
  mv -f "$CONF/git-token.tmp" "$CONF/git-token"
  printf '%s\n' "$(field gitUsername)" > "$CONF/git-username"
  cat > "$CONF/git-credential-helper" <<'__EXEORA_HELPER__'
#!/bin/sh
[ "$1" = get ] || exit 0
printf 'username=%s\npassword=%s\n' "$(cat "$HOME/.config/exeora/git-username")" "$(cat "$HOME/.config/exeora/git-token")"
__EXEORA_HELPER__
  chmod 700 "$CONF/git-credential-helper"
  git config --global "credential.https://$(field gitHost).helper" "$CONF/git-credential-helper"
  git config --global credential.useHttpPath false
fi
# `gh` is the CLI too: it asks the gateway who the owner of this instance is
# on GitHub each time it runs, and hands the real gh a token that is kept in
# memory and nowhere on this disk. The real one is put beside it by the tools
# step. Like the git helper it runs under whatever an agent starts, which has
# none of the service's environment, so it names the token and the gateway.
if [ "$(field ghShim)" = yes ]; then
  cat > "$BIN/gh.tmp" <<'__EXEORA_GH__'
#!/bin/sh
# Written by Exeora. The GitHub CLI itself is at ~/.local/share/exeora/bin/gh.
export EXEORA_MACHINE_TOKEN_FILE="${EXEORA_MACHINE_TOKEN_FILE:-$HOME/.config/exeora/machine-token}"
export EXEORA_GATEWAY_URL="${EXEORA_GATEWAY_URL:-$(cat "$HOME/.exeora/fields/gatewayUrl")}"
exec "$HOME/.local/bin/exeora" gh-shim -- "$@"
__EXEORA_GH__
  chmod 755 "$BIN/gh.tmp"
  mv -f "$BIN/gh.tmp" "$BIN/gh"
elif [ -f "$BIN/gh" ] && grep -Fq 'Written by Exeora' "$BIN/gh"; then
  # Left by a run that installed a newer CLI than this one.
  rm -f "$BIN/gh"
fi
git config --global push.autoSetupRemote true
git config --global user.name >/dev/null 2>&1 || git config --global user.name "Exeora Cloud"
git config --global user.email >/dev/null 2>&1 || git config --global user.email "cloud@exeora.dev"

# A base named by branch or tag is looked for on the remote now, with the
# credentials just set up, so a misspelt one fails here in seconds rather
# than as a machine that came up on the wrong branch. Only when it will be
# used: a workspace branch the remote already has is checked out as it is,
# base or no base. A commit id cannot be asked for this way; run.sh resolves
# it after the clone, or fails there.
# A machine without a base is the project's main one, on its default branch:
# that branch has to exist, since nothing here may invent it. A repository
# whose work is on `master` and a project set up as `main` is refused now, in
# words, rather than served from a branch the remote has never seen.
FROM="$(field createBranchFrom)"
if branch="$(git ls-remote "$(field repoUrl)" "refs/heads/$(field branch)" 2>/dev/null)"; then
  if [ -z "$branch" ] && [ -z "$FROM" ]; then
    echo "EXEORA_BOOTSTRAP_FATAL The branch $(field branch) does not exist in the repository."
    exit 4
  fi
  if [ -z "$branch" ] && [ -n "$FROM" ] && ! printf '%s' "$FROM" | grep -Eq '^[0-9a-f]{7,40}$' \
    && refs="$(git ls-remote "$(field repoUrl)" "refs/heads/$FROM" "refs/tags/$FROM" 2>/dev/null)" \
    && [ -z "$refs" ]; then
    echo "EXEORA_BOOTSTRAP_FATAL The base $FROM is not a branch or tag of the repository."
    exit 4
  fi
fi

# What the service runs: bring the checkout up to date, then become the CLI.
# A cold wake runs this again from the top, so it clones only once and never
# touches a checkout that holds another repository. The branch is set up in
# a second step with a marker of its own, so a run that cloned and then died
# finishes the job next time instead of serving whatever the clone left. Once
# it is set up the CLI does not wait for the fetch: that moves `origin/*` and
# never the branch or the files, so it runs beside the CLI.
cat > "$HOME/.exeora/run.sh" <<'__EXEORA_RUN__'
#!/bin/bash
set -euo pipefail
FIELDS="$HOME/.exeora/fields"
WS="$HOME/workspace"
READY="$WS/.git/exeora-checkout-ready"
REPO="$(cat "$FIELDS/repoUrl")"
BRANCH="$(cat "$FIELDS/branch")"
FROM="$(cat "$FIELDS/createBranchFrom")"
# Nothing inbound reaches the machine while it clones, and the CLI's own hold
# starts only once it runs: a task with the runtime keeps it awake until then,
# refreshed from the side and left to expire once the CLI has taken over.
hold() {
  curl -sf --unix-socket /.sprite/api.sock -X PUT -H 'Content-Type: application/json' \
    -d '{"expire":"5m"}' http://sprite/v1/tasks/exeora-setup >/dev/null 2>&1 || true
}
hold
( while sleep 120; do hold; done ) >/dev/null 2>&1 &
HOLDER=$!
trap 'kill "$HOLDER" 2>/dev/null || true' EXIT
# Whether `origin/*` is what the remote had at this start, in one word for
# whoever needs to know: `running`, `done` or `failed`. Written before the CLI
# runs, so nothing it starts can read the word of an earlier start: one that
# cannot be written, on a full disk, leaves no word at all.
FETCHED="$HOME/.exeora/origin-fetch"
fetched() {
  { printf '%s\n' "$1" > "$FETCHED.tmp" && mv -f "$FETCHED.tmp" "$FETCHED"; } 2>/dev/null \
    || rm -f "$FETCHED" "$FETCHED.tmp" || true
}
fetched running
# In seconds, for a fetch beside the CLI. Less than the five minutes of the
# hold asked for right before it starts, which is all that keeps the machine
# awake for it: nothing here refreshes that hold.
FETCH_LIMIT=240
# Whether git is talking to a remote for anybody else, from a folder of this
# home. Two fetches at once end with one of them refused, because the other
# moved a ref it had already read.
others() {
  local dir name state group
  for dir in /proc/[0-9]*; do
    name=""
    { read -r name < "$dir/comm"; } 2>/dev/null
    # git-remote-https too: the kernel keeps fifteen characters of a name.
    [ "$name" = git-remote-http ] || continue
    { read -r _ _ state _ group _ < "$dir/stat"; } 2>/dev/null || continue
    if [ "$state" = Z ] || [ "$group" = "$fetch" ]; then continue; fi
    case "$(readlink "$dir/cwd")" in "$home"/*) return 0 ;; esac
  done
  return 1
}
# Ends the fetch with everything it started. Only what talks to the host is
# told to end. Without it git gives up by itself, or finishes the refs it is
# writing: told to end right then, it can leave a lock that makes every later
# fetch of that branch fail. The pack it was receiving it leaves behind, so
# that goes here, by the name the fetch itself had open.
#
# A git that is still there five seconds later is killed, and may leave a lock
# then. No lock is ever removed here, whoever left it: nothing says for sure
# that no other program holds it. Git names the file when it is in the way.
stop_fetch() {
  [ -n "$fetch" ] || return 0
  local dir name group file partial=() hosts=()
  for dir in /proc/[0-9]*; do
    group=""
    { read -r _ _ _ _ group _ < "$dir/stat"; } 2>/dev/null
    [ "$group" = "$fetch" ] || continue
    for file in "$dir"/fd/*; do
      file="$(readlink "$file")"
      case "$file" in */objects/pack/tmp_pack_*) partial+=("$file") ;; esac
    done
    name=""
    { read -r name < "$dir/comm"; } 2>/dev/null
    [ "$name" = git ] || hosts+=("${dir#/proc/}")
  done
  [ "${#hosts[@]}" -eq 0 ] || kill -TERM "${hosts[@]}" 2>/dev/null
  for _ in {1..25}; do
    kill -0 -- "-$fetch" 2>/dev/null || break
    sleep 0.2
  done
  kill -KILL -- "-$fetch" 2>/dev/null
  wait "$fetch" 2>/dev/null
  [ "${#partial[@]}" -eq 0 ] || rm -f -- "${partial[@]}"
  fetch=""
}
# Whether what git said is worth another try: a ref that moved meanwhile, or
# the network. Not a login that was refused, whatever else it says: a host may
# shut out who comes back with it. Nor anything that is not known here.
worth_another() {
  if grep -Eqi 'authentication failed|access denied|permission denied|could not read (username|password)|error: 40[0-9]' "$1"; then
    return 1
  fi
  grep -Eqi 'incorrect old value|cannot lock ref|unable to update local ref|local refs could not be updated|could not resolve|failed to connect|could not connect|connection (refused|reset|timed out|was closed)|timed out|early eof|hung up unexpectedly|unexpected disconnect|empty reply|(recv|send) failure|error: 5[0-9][0-9]' "$1"
}
# The fetch beside the CLI. It gives way to any other one and starts over
# after it, and ends with the service: this is a child of the pid the CLI
# takes over, so another parent means that the CLI is gone. FETCH_HEAD is left
# to whoever runs git here, since a `git pull` reads its own back from it, and
# so is git's housekeeping, which would go on in the background.
#
# Somebody else's can have moved a ref that this one had read, and then it is
# tried again, as after an error of the network. For the same reason it looks
# for others more often in the first seconds, when most fetches are at work.
# Each look reads every process, so it does not go on like that for a host
# that is slow.
fetch_beside() {
  set +e
  local said="$HOME/.exeora/origin-fetch.err"
  local me="$BASHPID" home fetch="" parent
  home="$(cd "$HOME" && pwd -P)"
  local limit=$((SECONDS + FETCH_LIMIT)) soon=$((SECONDS + 10)) tries=3 again=0
  trap 'stop_fetch; rm -f "$said"; exit 0' TERM INT HUP
  while :; do
    parent=""
    read -r _ _ _ parent _ < "/proc/$me/stat"
    if [ "$parent" != "$$" ]; then
      stop_fetch
      rm -f "$said"
      return
    fi
    if [ "$SECONDS" -ge "$limit" ]; then break; fi
    if [ -n "$fetch" ] && ! kill -0 "$fetch" 2>/dev/null; then
      wait "$fetch"
      local status=$?
      fetch=""
      cat "$said" >&2
      if [ "$status" -eq 0 ]; then
        rm -f "$said"
        echo "run: fetch done" >&2
        fetched "done"
        return
      fi
      tries=$((tries - 1))
      if [ "$tries" -eq 0 ] || ! worth_another "$said"; then break; fi
      again=$((SECONDS + 2))
    fi
    if others; then
      stop_fetch
    elif [ -z "$fetch" ] && [ "$SECONDS" -ge "$again" ]; then
      # A process group of its own, to be ended as a whole.
      set -m
      LC_ALL=C git -C "$WS" fetch --prune --no-write-fetch-head --no-auto-gc origin \
        </dev/null 2>"$said" &
      fetch=$!
      set +m
    fi
    if [ "$SECONDS" -lt "$soon" ]; then sleep 0.05; else sleep 0.2; fi
  done
  stop_fetch
  rm -f "$said"
  echo "run: fetch failed, continuing with the local checkout" >&2
  fetched failed
}
# A repository by what it is on its host, however its address was written:
# no scheme, no user, no trailing slash or `.git`, and in one case.
identity() {
  printf '%s' "$1" | tr '[:upper:]' '[:lower:]' \
    | sed -E -e 's#^[a-z][a-z0-9+.-]*://##' -e 's#^[^@/]*@##' -e 's#/+$##' -e 's#\.git$##' -e 's#/+$##'
}
if [ ! -d "$WS/.git" ]; then
  git clone "$REPO" "$WS"
else
  # The stored value, not `remote get-url`: that one applies insteadOf
  # rewrites and would not compare equal to what was cloned.
  ORIGIN="$(git -C "$WS" config --get remote.origin.url || true)"
  if [ "$ORIGIN" != "$REPO" ] && [ "$(identity "$ORIGIN")" != "$(identity "$REPO")" ]; then
    # A repository that was renamed or moved is the same repository under
    # another address. The gateway says which addresses it had, and a
    # checkout of one of them follows it to the new one. A checkout of
    # anything else is another repository, and is never touched.
    KNOWN=""
    if [ -f "$FIELDS/previousRepoUrls" ]; then
      while IFS= read -r earlier || [ -n "$earlier" ]; do
        [ -n "$earlier" ] || continue
        if [ "$(identity "$earlier")" = "$(identity "$ORIGIN")" ]; then KNOWN=1; fi
      done < "$FIELDS/previousRepoUrls"
    fi
    if [ -z "$KNOWN" ]; then
      echo "run: $WS holds another repository" >&2
      exit 1
    fi
    echo "run: the repository moved, following it to its new address"
    git -C "$WS" remote set-url origin "$REPO"
  fi
fi
BESIDE=""
if [ ! -f "$READY" ]; then
  git -C "$WS" fetch --prune origin
  # The exact remote-tracking ref, just fetched: a pattern would also match
  # a longer name ending the same way, such as topic/<branch>.
  if git -C "$WS" rev-parse --verify --quiet "refs/remotes/origin/$BRANCH" >/dev/null; then
    git -C "$WS" checkout -B "$BRANCH" "origin/$BRANCH"
  else
    # Only a workspace, which always names a base, makes a branch; the main
    # machine's branch is the project's default and has to be there already.
    # A base that cannot be found is a failure, never quietly something else.
    if [ -z "$FROM" ]; then
      echo "run: the branch $BRANCH does not exist in the repository" >&2
      exit 1
    fi
    if git -C "$WS" rev-parse --verify --quiet "origin/$FROM" >/dev/null; then BASE="origin/$FROM"
    elif git -C "$WS" rev-parse --verify --quiet "$FROM^{commit}" >/dev/null; then BASE="$FROM"
    else
      echo "run: the base $FROM is not a branch, tag or commit of the repository" >&2
      exit 1
    fi
    git -C "$WS" checkout --no-track -B "$BRANCH" "$BASE"
    git -C "$WS" config "branch.$BRANCH.remote" origin
    git -C "$WS" config "branch.$BRANCH.merge" "refs/heads/$BRANCH"
  fi
  touch "$READY"
  fetched "done"
else
  BESIDE=1
fi
# A repository that keeps files in LFS pushes them through a hook of its own,
# which git-lfs puts in the checkout and nowhere else. Without it a push sends
# the pointer and leaves the file on this machine. Asked for on every start,
# since a cold wake does not clone again, and never a reason to stop.
if command -v git-lfs >/dev/null 2>&1; then
  git -C "$WS" lfs install >/dev/null 2>&1 || echo "run: git-lfs could not set its hooks, continuing" >&2
fi
# The refresher must not outlive this script: exec keeps the pid, not the
# children, and a stray refresher would hold the machine awake for good.
kill "$HOLDER" 2>/dev/null || true
trap - EXIT
hold
if [ -n "$BESIDE" ]; then
  echo "run: fetching beside the CLI, origin/* may be behind the remote until it is done" >&2
  fetch_beside &
fi
exec "$HOME/.local/bin/exeora" --json connect --cloud
__EXEORA_RUN__
chmod 700 "$HOME/.exeora/run.sh"

# Memory limits: a root helper the CLI calls through sudo on every start,
# because cgroup state does not survive a cold wake. Without sudo the CLI
# simply runs commands unlimited, and says so in its log.
cat > "$HOME/.exeora/exeora-cgroup" <<'__EXEORA_CGROUP__'
#!/bin/sh
# exeora-cgroup setup | enter <pid>: a delegated cgroup v2 subtree for the
# commands the Exeora CLI runs, owned by the CLI's user.
set -eu
root="${EXEORA_CGROUP_ROOT:-/sys/fs/cgroup/exeora}"
user="${EXEORA_CGROUP_USER:-sprite}"
setup() {
  grep -qw memory /sys/fs/cgroup/cgroup.controllers || exit 2
  grep -qw memory /sys/fs/cgroup/cgroup.subtree_control || echo +memory > /sys/fs/cgroup/cgroup.subtree_control
  mkdir -p "$root/cli"
  echo +memory > "$root/cgroup.subtree_control"
  chown -R "$user:$user" "$root"
}
case "${1:-}" in
  setup) setup ;;
  enter)
    setup
    echo "$2" > "$root/cli/cgroup.procs"
    echo -1000 > "/proc/$2/oom_score_adj"
    ;;
  *) echo "usage: exeora-cgroup setup | enter <pid>" >&2; exit 64 ;;
esac
__EXEORA_CGROUP__
if sudo -n install -o root -g root -m 0755 "$HOME/.exeora/exeora-cgroup" /usr/local/sbin/exeora-cgroup 2>/dev/null \
  && sudo -n /usr/local/sbin/exeora-cgroup setup 2>/dev/null; then
  log "memory limits enabled"
else
  log "warning: memory limits unavailable on this machine"
fi
rm -f "$HOME/.exeora/exeora-cgroup"

rm -f "$PAYLOAD"
log "done"
echo EXEORA_BOOTSTRAP_OK
