#!/usr/bin/env bash
#
# Put a Telium homeserver on this box as one static binary under systemd, and
# leave it updating itself.
#
# This is the native path's counterpart to install.sh, and it exists for the
# same reason that file exists: a documented sequence of nine commands gets
# skimmed, and the step that gets skipped is always the one at the bottom.
# Here the sequence is one command with the domain as its argument:
#
#   bash deploy/install-native.sh chat.example.com    # from a complete checkout
#   # No checkout needed: see deploy/bootstrap-native.sh
#
# Everything the box needs is derived from that one piece of information a
# human actually has. The config is written, not seeded-and-explained; the
# binary is downloaded from the rolling `server-latest` release and checked
# against the sha256 the release publishes; the updater and its timer go on
# with updates enabled, because a default that has to be turned on by a
# command nobody runs is not a default.
#
# DNS and TLS are completed outside the installer. Registration uses the
# centralized official client, and administrative access is granted locally.
#
# Safe to run twice. What is ours -- the binary, the units, the updater --
# is replaced every time, which is how this machinery upgrades. What is
# theirs -- telium.toml, update.conf, and everything under the data and
# backup directories -- is created once and never touched again.

set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO=telium-chat/telium
ROLLING=server-latest

BIN=/usr/local/bin/telium-server
UPDATE_BIN=/usr/local/sbin/telium-update-native
ETC=/etc/telium
CONF=$ETC/telium.toml
EXAMPLE=$ETC/telium.example.toml
UPD_CONF=$ETC/update.conf
DATA=/var/lib/telium
BACKUPS=/var/backups/telium

say()  { printf '  %s\n' "$*"; }
step() { printf '\n== %s\n' "$*"; }
die()  { printf 'error: %s\n' "$*" >&2; exit 1; }

# ---------------------------------------------------------------- the domain

# The domain is the one input, and it is worth being strict about: it becomes
# the half of every account id this server ever mints, and the check tool
# would refuse it at startup anyway -- better here, before anything is
# written, than at ExecStartPre afterwards.
[ $# -le 1 ] || { echo "usage: sudo $0 [domain]" >&2; exit 2; }

# Normalize "$1" into $DOMAIN, or set $domain_err and return 1.
fail() { domain_err="$*"; return 1; }
check_domain() {
  DOMAIN="${1,,}"
  case "$DOMAIN" in
    http://*|https://*) DOMAIN="${DOMAIN#*://}" ;;
    *://*) { fail "only http(s) URLs or bare DNS names are supported"; return 1; } ;;
  esac
  DOMAIN="${DOMAIN%%/*}"
  DOMAIN="${DOMAIN%.}"
  [ "${#DOMAIN}" -le 253 ] || { fail "domain is too long (maximum 253 characters)"; return 1; }
  [[ "$DOMAIN" == *.* ]] || { fail "refusing a dotless name ($DOMAIN)"; return 1; }
  [[ "$DOMAIN" != *..* && "$DOMAIN" != .* && "$DOMAIN" != *. ]] ||
    { fail "'$DOMAIN' contains an empty DNS label"; return 1; }
  [[ "$DOMAIN" =~ ^[a-z0-9.-]+$ ]] || { fail "'$DOMAIN' contains invalid DNS characters"; return 1; }
  IFS='.' read -r -a labels <<< "$DOMAIN"
  for label in "${labels[@]}"; do
    [ "${#label}" -le 63 ] || { fail "DNS label '$label' is longer than 63 characters"; return 1; }
    [[ "$label" =~ ^[a-z0-9]([a-z0-9-]*[a-z0-9])?$ ]] ||
      { fail "'$label' is not a valid DNS label (cannot begin or end with a hyphen)"; return 1; }
  done
  case "$DOMAIN" in
    localhost|localhost.*|example.com|*.example.com|example.org|*.example.org|example.net|*.example.net|yourdomain.com|*.yourdomain.com|change.me)
      { fail "'$DOMAIN' is a placeholder, not your real domain"; return 1; } ;;
  esac
  return 0
}

# The domain is a question like any other, so there is no example domain in
# the command for anyone to paste unedited. An argument still works for
# scripted runs and the test suite.
domain_err=""
if [ $# -eq 1 ]; then
  check_domain "$1" || die "$domain_err"
else
  [ -t 0 ] || die "this needs a terminal to ask which domain to use; run it from a shell session"
  while :; do
    printf '\nWhat domain will people use to reach this server? (for example: chat.yourdomain.com)\n'
    printf '  It becomes part of every account name and cannot be changed later.\n> '
    read -r answer || die "could not read your answer"
    if check_domain "$answer"; then break; fi
    printf '  %s -- try again\n' "$domain_err"
  done
fi

# ------------------------------------------------------------------ the host

# Root is needed for /usr/local, /etc/systemd and the telium user. Unlike the
# container path there is no registry credential tied to an account, so no
# ordinary user has to own anything afterwards -- but running this as a login
# root shell is still worth a word, not a refusal.
[ "$(id -u)" -eq 0 ] || die "run as root (or with sudo); installation writes to /usr/local, /etc and /var"

command -v curl      >/dev/null 2>&1 || die "curl is not installed; use bootstrap-native.sh to install prerequisites or install curl manually"
command -v tar       >/dev/null 2>&1 || die "tar is not installed"
command -v sha256sum >/dev/null 2>&1 || die "sha256sum is not installed"
command -v systemctl >/dev/null 2>&1 || die "this box does not use systemd; there is no native path without it"
command -v runuser   >/dev/null 2>&1 || die "runuser is required to audit the config as the service user"
command -v useradd   >/dev/null 2>&1 || die "useradd is required to create the telium service user"

# Catch incomplete, individually downloaded installers before modifying the host.
# bootstrap-native.sh always fetches these files together.
for required_file in storage-wizard.sh setup-caddy.sh update-native.sh telium-server.service telium-update-native.service telium-update-native.timer; do
  [ -f "$here/$required_file" ] ||
    die "missing $required_file beside install-native.sh; use bootstrap-native.sh or download the complete deploy directory"
done

machine="$(uname -m)"
case "$machine" in
  x86_64)  ARCH=x86_64 ;;
  aarch64) ARCH=aarch64 ;;
  *) die "$machine is not an architecture releases are published for (x86_64, aarch64)" ;;
esac

# Protect the existing server identity before writing or restarting anything.
# A domain change requires Telium's explicit relocation protocol, not reinstall.
if [ -e "$CONF" ]; then
  [ -f "$CONF" ] || die "$CONF exists but is not a regular file"
  existing_name="$(sed -nE 's/^[[:space:]]*server_name[[:space:]]*=[[:space:]]*"([^"]+)"[[:space:]]*(#.*)?$/\1/p' "$CONF" | head -n 1)"
  [ -n "$existing_name" ] || die "cannot verify server_name in $CONF; do not reinstall a server with an unknown identity"
  [ "${existing_name,,}" = "$DOMAIN" ] || die "this machine is configured as '$existing_name', not '$DOMAIN'; use the domain relocation procedure, not the installer"
fi

service_was_active=0
if systemctl is-active --quiet telium-server.service 2>/dev/null; then
  service_was_active=1
fi

# Recover an interrupted first install if the binary exists but no config
# was ever committed and there is no database or running service to protect.
existing_install=0
if [ -e "$BIN" ]; then
  [ -f "$BIN" ] && [ -x "$BIN" ] ||
    die "$BIN exists but is not a runnable regular file; refusing to overwrite it"
  if [ -f "$CONF" ]; then
    existing_install=1
  elif [ "$service_was_active" -eq 1 ] ||
       { [ -d "$DATA" ] && [ -n "$(find "$DATA" -mindepth 1 -print -quit)" ]; } ||
       { [ -d "$BACKUPS" ] && [ -n "$(find "$BACKUPS" -mindepth 1 -print -quit)" ]; }; then
    die "$BIN exists without $CONF, but server data or backups remain; restore the original config before continuing"
  else
    say "an earlier install was interrupted before it saved anything; continuing it"
  fi
elif [ -e "$CONF" ]; then
  die "$CONF exists without the installed server binary; restore the binary through the recovery procedure before rerunning"
fi

# Do not leave a partially provisioned server just because unattended setup
# forgot to supply its mandatory registration policy.
if { [ ! -f "$CONF" ] || ! grep -qE '^[[:space:]]*\[registration\][[:space:]]*(#.*)?$' "$CONF"; } &&
   [ -z "${TELIUM_REGISTRATION:-}" ] && [ ! -t 0 ]; then
  die "unattended setup requires TELIUM_REGISTRATION=closed or TELIUM_REGISTRATION=open; refusing to guess"
fi

step "Installing for chat on $DOMAIN ($machine)"
say "this setup runs as root, but the server itself runs as a separate, restricted 'telium' user"
if [ "${SUDO_USER:-root}" = root ]; then
  say "afterwards, log in as a normal user and use sudo for admin tasks instead of working as root"
fi

# ---------------------------------------------------------------- the binary
#
# The rolling release is the address for new installs -- the same one the
# updater will follow from its first tick. The sha256 comes from the same
# release over TLS, which makes this check about transport mistakes rather
# than about a motivated attacker; the stronger chain (the signed manifest,
# verified in the binary) takes over from the updater's first run, and every
# run after that.

if [ "$existing_install" -eq 1 ]; then
  step "Existing server"
  say "keeping the server that is already installed; the updater takes care of upgrades"
else
  step "Downloading the server"
  tmp="$(mktemp -d)"
  trap 'rm -rf "$tmp"' EXIT
  base="https://github.com/$REPO/releases/download/$ROLLING"
  asset="telium-server-linux-$ARCH.tar.gz"

  curl -fsSL --connect-timeout 15 --max-time 900 -o "$tmp/$asset" "$base/$asset" \
    || die "the download from $base failed"
  curl -fsSL --connect-timeout 15 --max-time 60 -o "$tmp/SHA256SUMS-server" "$base/SHA256SUMS-server" \
    || die "could not fetch the SHA256SUMS the release publishes"

  grep "  $asset\$" "$tmp/SHA256SUMS-server" | (cd "$tmp" && sha256sum --check --quiet -) \
    || die "the downloaded archive does not match the sha256 the release published; it is deleted"
  tar -xzf "$tmp/$asset" -C "$tmp" telium-server telium.example.toml \
    || die "the downloaded archive is not the archive it claimed to be"

  commit="$("$tmp/telium-server" version 2>/dev/null | sed -n 's/^commit=//p')"
  [ -n "$commit" ] || die "the downloaded binary does not run here, or does not name a commit"

  # Fail before modifying the machine if the released binary is too old to
  # support private registration, which is part of this installer's contract.
  "$tmp/telium-server" registration-code --help >/dev/null 2>&1 \
    || die "the latest published server binary does not support registration codes yet; wait for a compatible release"

  install -Dm755 "$tmp/telium-server" "$BIN"
  install -Dm644 "$tmp/telium.example.toml" "$EXAMPLE"
  say "installed the Telium server (build ${commit:0:12}) at $BIN"
  say "a sample config explaining every setting is at $EXAMPLE"
fi

# ------------------------------------------------------------ user and paths

step "User and directories"

id telium >/dev/null 2>&1 || useradd --system --home-dir "$DATA" --shell /usr/sbin/nologin telium
install -d -o telium -g telium -m 750 "$DATA"
install -d -o telium -g telium -m 700 "$BACKUPS"
install -d -m 755 "$ETC"

# Run every CLI command from systemd's WorkingDirectory. Otherwise relative
# secret paths (notably mfa.key) resolve against the installer's current
# directory, which may be root-owned and unwritable by the service account.
as_telium() (
  cd "$DATA"
  # Normal daemon logging is unchanged; setup CLIs only need warnings/errors.
  RUST_LOG="${RUST_LOG:-warn}" runuser -u telium -- "$BIN" --config "$CONF" "$@"
)

# --------------------------------------------------------------- the config
#
# Ask who may sign up. Sets $registration to open or closed.
ask_registration() {
  printf '\nLet anyone create an account on this server? [y/N]\n'
  printf '  y = public: anybody who finds your server can sign up.\n'
  printf '  N = private: only people you give a registration code to can sign up.\n'
  printf '  You can change this later in %s.\n> ' "$CONF"
  read -r answer || die "could not read your answer"
  case "$answer" in
    y|Y|yes|YES) registration=open ;;
    ""|n|N|no|NO) registration=closed ;;
    *) die "please answer y (yes) or n (no)" ;;
  esac
}

# Ask whether to set up HTTPS now. Sets $https_choice to caddy or manual.
# Unattended runs do nothing unless TELIUM_HTTPS=caddy is set, because HTTPS
# needs DNS and open ports that only the person at the keyboard can vouch for.
ask_https() {
  https_choice="${TELIUM_HTTPS:-}"
  if [ -z "$https_choice" ]; then
    if [ ! -t 0 ] || { ! command -v apt-get >/dev/null 2>&1 && ! command -v caddy >/dev/null 2>&1; }; then
      https_choice=manual
      return 0
    fi
    printf '\nSet up HTTPS for %s automatically? [y/N]\n' "$DOMAIN"
    printf '  Browsers and other servers need HTTPS to talk to you. This installs Caddy, a\n'
    printf '  small web server that gets and renews a free certificate for you.\n'
    printf '  Say N if you already have a web server or tunnel (for example Cloudflare)\n'
    printf '  handling this; the end of the setup shows how to connect it by hand.\n'
    printf '  Before you say y:\n'
    printf '    - DNS for %s must already point at this machine, and\n' "$DOMAIN"
    printf '    - ports 80 and 443 must be open to the internet.\n> '
    read -r answer || die "could not read your answer"
    case "$answer" in
      y|Y|yes|YES) https_choice=caddy ;;
      ""|n|N|no|NO) https_choice=manual ;;
      *) die "please answer y (yes) or n (no)" ;;
    esac
  fi
  case "$https_choice" in
    caddy|manual) : ;;
    *) die "TELIUM_HTTPS must be caddy or manual" ;;
  esac
}

https_choice=manual
https_result=skipped   # skipped | ok | pending | manual | failed
#
# Preserve all existing configuration on reruns. The one exception is
# installer-generated configs missing [registration] from older releases:
# they receive an appended safe registration section after the operator chooses.

# Ask whether to take part in telium.chat's automatic account-home referrals.
# Sets $recommendations to yes or no. Only meaningful for open registration.
ask_recommendations() {
  printf '\nShow this server to new people looking for a home on telium.chat? [y/N]\n'
  printf '  y = telium.chat may suggest this server to people signing up. This sets\n'
  printf '      accepting = true under [registration.recommendations].\n'
  printf '  N = stay out of automatic suggestions (the default).\n'
  printf '  You also need to list this domain at https://telium.chat/list; both\n'
  printf '  sides must opt in. You can change this later in %s.\n> ' "$CONF"
  read -r answer || die "could not read your answer"
  case "$answer" in
    y|Y|yes|YES) recommendations=yes ;;
    ""|n|N|no|NO) recommendations=no ;;
    *) die "please answer y (yes) or n (no)" ;;
  esac
}

step "Configuration"

if [ -e "$CONF" ]; then
  say "$CONF already exists; keeping it as it is"
else
  # Choose registration once; storage defaults depend on public vs private.
  # Existing configs never enter this path and are not rewritten.
  registration="${TELIUM_REGISTRATION:-}"
  if [ -z "$registration" ]; then
    [ -t 0 ] || die "unattended setup requires TELIUM_REGISTRATION=closed or TELIUM_REGISTRATION=open"
    ask_registration
  fi
  case "$registration" in
    open|closed) : ;;
    *) die "TELIUM_REGISTRATION must be open or closed" ;;
  esac
  ask_https

  # New-install media and backup policy, with defaults based on actual disk
  # space. Unattended operators may override each choice using TELIUM_* vars.
  # shellcheck source=storage-wizard.sh
  source "$here/storage-wizard.sh"
  storage_wizard "$DATA" "$BACKUPS" "$registration" ||
    die "invalid media/backup choices; no server configuration was written"

  # Write to a temporary file so interruption never leaves truncated TOML.
  generated_conf="$(mktemp "$ETC/.telium.toml.XXXXXX")"
  chown telium:telium "$generated_conf"
  chmod 600 "$generated_conf"
  cat > "$generated_conf" <<EOF
# Written by deploy/install-native.sh for $DOMAIN. Every setting not listed
# here keeps its compiled-in default; $EXAMPLE annotates all of them.

# Identity, not a hostname: this is the half of a user id after the colon,
# and it is baked into every id and signature this server ever mints.
server_name = "$DOMAIN"

# Where clients and other servers reach us, published at
# /.well-known/telium/server. Requires the TLS that goes in front of us.
public_base_url = "https://$DOMAIN"

# Loopback only: the reverse proxy or tunnel in front of us is the public side.
bind = "127.0.0.1:8448"

database_url = "sqlite://$DATA/telium.db?mode=rwc"
media_dir = "$DATA/media"

[media_policy]
# Explicit new-install policy; never modified by installer reruns.
default = "$storage_policy"
quota_bytes = "$storage_user_quota"
max_file_bytes = "$storage_file_max"
max_total_bytes = "$storage_media_total"
min_free_bytes = "$storage_media_free"
# The hard age below applies only to attachments. Leave general media TTL
# unset so avatars and other profile assets do not unexpectedly expire.
# Clients may still request shorter lifetimes explicitly.
default_expiry_secs = 0
max_expiry_secs = 0
attachment_max_age_days = $storage_retention_days

[rate_limit]
# The proxy's address, so rate limits apply to real clients and not to it.
trusted_proxies = ["127.0.0.1"]

[backup]
# Archives outside the data directory, and the key beside them: the key is
# the whole of the restore, so it wants copying off this machine the day the
# server logs that it minted one.
dir = "$BACKUPS/archives"
key_file = "$BACKUPS/backup.key"
enabled = true
interval_secs = "$storage_backup_interval"
keep = $storage_backup_keep
media_mode = "$storage_backup_media_mode"
min_free_bytes = "$storage_backup_free"

[mfa]
# An absolute path also works for ad-hoc CLI commands run outside the
# systemd working directory. Keep this key separate from database backups.
key_file = "$DATA/mfa.key"

[web]
# Every homeserver uses the centrally hosted Telium client.
client_url = "https://telium.chat"
invite_portal = "https://telium.chat"
EOF
  mv -f "$generated_conf" "$CONF"
  say "saved your settings to $CONF"
fi

# --------------------------------------------------------- registration setup
#
# The native server does not give the first signup administrator privileges.
# Existing operator-specified [registration] settings are never overwritten.
if ! grep -qE '^[[:space:]]*\[registration\][[:space:]]*(#.*)?$' "$CONF"; then
  if ! grep -Fq "# Written by deploy/install-native.sh for " "$CONF"; then
    die "$CONF is not an installer-generated config; configure [registration] before continuing"
  fi
  registration="${registration:-${TELIUM_REGISTRATION:-}}"
  if [ -z "$registration" ]; then
    [ -t 0 ] || die "unattended setup requires TELIUM_REGISTRATION=closed or TELIUM_REGISTRATION=open; refusing to guess"
    ask_registration
  fi
  case "$registration" in
    open) registration_bool=true ;;
    closed) registration_bool=false ;;
    *) die "TELIUM_REGISTRATION must be open or closed" ;;
  esac
  # Public-list participation only makes sense when anyone can sign up. Unattended
  # runs never opt in unless TELIUM_RECOMMENDATIONS=yes is set.
  recommendations="${TELIUM_RECOMMENDATIONS:-}"
  if [ "$registration" = closed ]; then
    recommendations=no
  elif [ -z "$recommendations" ]; then
    if [ -t 0 ]; then ask_recommendations; else recommendations=no; fi
  fi
  case "$recommendations" in
    yes) recommendations_bool=true ;;
    no) recommendations_bool=false ;;
    *) die "TELIUM_RECOMMENDATIONS must be yes or no" ;;
  esac
  # The sign-up ceiling comes from the storage questions, which only a fresh
  # install asks; an older config gaining [registration] keeps no ceiling.
  capacity_section=""
  if [ -n "${storage_signup_max:-}" ]; then
    capacity_section="[registration.capacity]
# Sign-ups close by themselves at either limit, and reopen when there is room.
# Registration codes cannot get past them. 0 turns a limit off.
max_accounts = $storage_signup_max
min_free_bytes = \"$storage_signup_free\"

"
  fi
  # An interrupted append must not strand a partial [registration] section.
  registration_conf="$(mktemp "$ETC/.telium-registration.XXXXXX")"
  cat "$CONF" > "$registration_conf"
  cat >> "$registration_conf" <<EOF

[registration]
# New accounts never become server administrators simply by registering.
# Grant the operator's account admin locally after signing up.
first_account_is_admin = false
open = $registration_bool
admins = []

$capacity_section[registration.recommendations]
# Automatic referrals from telium.chat's public list. Both this and the
# registry listing must opt in; either side can pause referrals.
accepting = $recommendations_bool
EOF
  chown telium:telium "$registration_conf"
  chmod 600 "$registration_conf"
  mv -f "$registration_conf" "$CONF"
  if [ "$registration" = closed ]; then
    say "registration PRIVATE: only people with a registration code can sign up"
  else
    say "registration OPEN: anyone can sign up. Nobody becomes an admin automatically;"
    say "you will make your own account the admin in the last step"
  fi
  if [ "$recommendations_bool" = true ]; then
    say "public list: this server will accept telium.chat referrals once listed at https://telium.chat/list"
  fi
else
  say "keeping the sign-up setting already in $CONF"
fi

# ----------------------------------------------------------------- the units

step "systemd"

install -Dm755 "$here/update-native.sh" "$UPDATE_BIN"

# Preserve existing service units, including direct edits or symlinks. Custom
# changes should normally live in systemd drop-ins (systemctl edit), but
# silently replacing a hand-edited unit is never safe.
install_unit() {
  local source="$1" target="$2"
  if [ -e "$target" ] || [ -L "$target" ]; then
    if ! cmp -s "$source" "$target"; then
      say "preserved existing $target (differs from the shipped unit)"
      say "  review changes and prefer 'systemctl edit' drop-ins for overrides"
    fi
  else
    install -Dm644 "$source" "$target"
  fi
}
install_unit "$here/telium-server.service" /etc/systemd/system/telium-server.service
install_unit "$here/telium-update-native.service" /etc/systemd/system/telium-update-native.service
install_unit "$here/telium-update-native.timer" /etc/systemd/system/telium-update-native.timer

if [ -e "$UPD_CONF" ]; then
  say "$UPD_CONF already exists; left alone"
else
  cat > "$UPD_CONF" <<'EOF'
# Read by telium-update-native on every tick. Delete a line to fall back to
# its default, which is the empty value shown.
TELIUM_UPDATES=automatic
# TELIUM_PIN=            a commit to hold; empty follows the channel
# TELIUM_PIN_REASON=     why a pin is there; a pin without a reason is reported on every run
# TELIUM_UPDATE_WINDOW=  HH:MM-HH:MM; empty means any time
# TELIUM_ARTIFACT=       server-linux-x86_64 or server-linux-aarch64; empty follows this CPU
# TELIUM_HEALTH_URL=    local health URL if you changed the default 127.0.0.1:8448 bind
# TELIUM_HEALTH_RETRIES=30  checks after restart before reporting a failure
EOF
  say "$UPD_CONF written: automatic updates are ON"
fi

systemctl daemon-reload
say "system services installed"

# ------------------------------------------------------------------- check
#
# The same audit the unit runs at every start, here with the new binary
# against the new config -- so a finding is a person reading a line now
# instead of a unit that refuses to start in five minutes.

step "Checking the settings"

# Installation requires root, but the service itself runs as User=telium.
# Validate under that actual identity. Show actionable warnings, not default notices.
# A newly checked-out installer may be newer than the published release.
# Older binaries accept `check` but not the new `--installation` presentation.
if "$BIN" check --help 2>/dev/null | grep -q -- '--installation'; then
  check_args=(check --installation)
else
  check_args=(check)
fi
if ! as_telium "${check_args[@]}"; then
  echo "error: the configuration did not pass as the telium service user; check $CONF and rerun $0 $DOMAIN" >&2
  exit 1
fi

# ------------------------------------------------------------------- start

step "Starting"

systemctl enable --now telium-server.service telium-update-native.timer
say "the Telium server and its automatic updater will now start on every boot"

if [ "$existing_install" -eq 1 ] && [ "$service_was_active" -eq 1 ]; then
  # The updater uses the signed release manifest, takes a verified local
  # backup, swaps atomically and restarts. Without --now it respects breaking
  # release holds, update windows and operator-selected manual mode.
  # It may stage an update rather than install one; that is intentional.
  step "Checking for server updates"
  "$UPDATE_BIN" || die "native updater failed; inspect its output and journalctl -u telium-server before retrying"
elif [ "$existing_install" -eq 1 ]; then
  say "existing service was stopped; started without attempting an upgrade"
fi

# The server binds loopback, so its own health endpoint answers as soon as
# the process is up, whatever DNS and TLS are doing.
ok=""
for _ in 1 2 3 4 5 6 7 8 9 10; do
  if curl -fsS --max-time 2 http://127.0.0.1:8448/_telium/v1/health >/dev/null 2>&1; then
    ok=1; break
  fi
  sleep 1
done
[ -n "$ok" ] || die "the health endpoint on 127.0.0.1:8448 did not answer; look at: journalctl -u telium-server -n 50"
say "the server is running (listening on this machine only, at 127.0.0.1:8448)"

# ------------------------------------------------------ private registration
# The database exists now and is owned by telium, not root. The bootstrap
# code is minted once, shown once, and never stored in plaintext.
step "Registration"
# Capture the CLI's own effective-policy result instead of guessing from
# a hand-parsed TOML boolean. The code is still shown only once to stdout.
registration_result="$(as_telium registration-code bootstrap)" \
  || die "could not create the setup registration code"
case "$registration_result" in
  "registration is public;"*)
    registration_state=open
    say "sign-ups are public, so no registration code is needed"
    ;;
  "Initial private registration code"*)
    registration_state=new_private
    printf '%s\n' "$registration_result"
    ;;
  "the initial code was already created"*)
    registration_state=existing_private
    printf '%s\n' "$registration_result"
    ;;
  *) die "unexpected response from registration-code bootstrap; check the server version" ;;
esac

# ------------------------------------------------------------------- HTTPS
#
# Only on a first install, and only if the operator asked for it. A failure
# here never fails the install: the server is already running, and the same
# script can be rerun later by itself.

if [ "$existing_install" -eq 0 ] && [ "$https_choice" = caddy ]; then
  https_exit=0
  bash "$here/setup-caddy.sh" "$DOMAIN" || https_exit=$?
  case "$https_exit" in
    0) https_result=ok ;;
    3) https_result=pending ;;   # Caddy is running; no certificate yet
    4) https_result=manual ;;    # your own Caddyfile; setup-caddy printed the line to add
    *) https_result=failed
       printf '\n  !! HTTPS setup FAILED. Caddy is not serving %s; the reason is printed above.\n' "$DOMAIN"
       say "The server itself is installed and running. The last step below shows how to retry." ;;
  esac
fi

# ------------------------------------------------------------ what is left
#
# DNS and HTTPS may need setup outside the installer; the centralized client
# handles account creation. Only a person with local machine access can grant
# server admin.

caddy_script_url="https://raw.githubusercontent.com/telium-chat/telium/main/deploy/setup-caddy.sh"

if [ "$existing_install" -eq 1 ]; then
  step "Existing server checked"
  say "your settings and your admin access were left as they were"
  say "check that other servers can find you: curl -fsS https://$DOMAIN/.well-known/telium/server"
  say "web client: https://telium.chat"
  if ! curl -fsS --max-time 8 "https://$DOMAIN/.well-known/telium/server" >/dev/null 2>&1; then
    say "that address is not answering over HTTPS yet. To set up HTTPS with Caddy:"
    say "  curl -fsSLo /tmp/telium-setup-caddy.sh $caddy_script_url"
    say "  sudo bash /tmp/telium-setup-caddy.sh"
  fi
  if [ "$registration_state" = existing_private ]; then
    say "Enter your saved registration code to add an account."
    say "If it is lost or expired, make a new one on this server:"
    say "  ( cd $DATA && runuser -u telium -- $BIN --config $CONF registration-code create )"
  elif [ "$registration_state" = open ]; then
    say "Sign-ups are open; no registration code is needed."
  else
    say "Save the first registration code printed above."
  fi
else
  step "What to do next"

  n=0
  if [ "$https_result" = ok ]; then
    say "HTTPS is set up and working: https://$DOMAIN"
  else
    n=$((n + 1))
    say "$n. Point DNS at this machine. In your domain's DNS settings, add an A record"
    say "   for $DOMAIN that points to this machine's public IP address."
    n=$((n + 1))
    case "$https_result" in
      pending)
        say "$n. HTTPS: Caddy is installed and running, and gets the certificate by itself"
        say "   once DNS points here (ports 80 and 443 must be open). Its log:"
        say "     journalctl -u caddy -n 50"
        ;;
      manual)
        say "$n. HTTPS: add the import line shown above to your Caddyfile, then:"
        say "     systemctl reload caddy"
        ;;
      failed)
        say "$n. HTTPS: automatic setup FAILED (the reason is printed above)."
        say "   Fix that, then retry just this step:"
        say "     curl -fsSLo /tmp/telium-setup-caddy.sh $caddy_script_url"
        say "     sudo bash /tmp/telium-setup-caddy.sh"
        ;;
      *)
        say "$n. Set up HTTPS. The easiest way is Caddy, which gets a free certificate for you."
        say "   DNS must already point here, and ports 80 and 443 must be open:"
        say "     curl -fsSLo /tmp/telium-setup-caddy.sh $caddy_script_url"
        say "     sudo bash /tmp/telium-setup-caddy.sh"
        ;;
    esac
    say "   Already using a Cloudflare Tunnel or another proxy? Instructions:"
    say "     https://docs.telium.chat/self-hosting/exposing/"
    say "   Check that it works with:"
    say "     curl -fsS https://$DOMAIN/.well-known/telium/server"
  fi
  n=$((n + 1))
  say "$n. Create your account: open https://telium.chat and sign up using this server."
  case "$registration_state" in
    new_private)
      say "   Enter the one-time registration code shown above. Save it somewhere safe."
      ;;
    existing_private)
      say "   Enter your saved registration code."
      say "   If it is lost or expired, make a new one on this machine:"
      say "     ( cd $DATA && runuser -u telium -- $BIN --config $CONF registration-code create )"
      ;;
    open)
      say "   Sign-ups are open; no registration code is needed."
      ;;
  esac
  n=$((n + 1))
  say "$n. Make your account the server admin. After you have signed up, run this on"
  say "   this machine, replacing USERNAME with the name you signed up with:"
  say "     ( cd $DATA && runuser -u telium -- $BIN --config $CONF admin recover USERNAME --reason \"Initial server owner\" )"
  say "   (You can write just the name, or the full form @name:$DOMAIN.)"
  say "   Double-check the username first, then sign in to that account."
  say ""
  if [ "$registration_state" != open ]; then
    say "More registration codes can be made in the admin area under Registration codes."
  fi
  say "To change who can sign up later, edit [registration] open in $CONF"
  say "and restart the server: systemctl restart telium-server"
  say ""
  say "Voice calls work out of the box using Telium's shared relay. Running your own"
  say "is optional: https://docs.telium.chat/self-hosting/sfu/"
fi
