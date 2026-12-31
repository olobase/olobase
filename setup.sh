#!/usr/bin/env bash
# Olobase setup wizard.
#
#   ./setup.sh
#
# Asks a few questions, writes deploy/.env with fresh secrets, downloads
# the olobase image and starts olobase + PostgreSQL + QLever with docker compose.
# Run it once per installation; afterwards use docker compose directly.
#
#   ./setup.sh admin-password        sets or changes the admin password
#   ./setup.sh sign-out-everywhere   ends every session
#
# Non-interactive use: set the answers as environment variables
# (OLOBASE_BASE_IRI, OLOBASE_PORT, OLOBASE_BIND, OLOBASE_LANGUAGES,
# OLOBASE_FALLBACK, OLOBASE_TYPE_PROPERTY, OLOBASE_SUBTYPE_PROPERTY,
# OLOBASE_CORS_ORIGINS, OLOBASE_ADMIN_PASSWORD, INSTALL_PANEL,
# PANEL_PORT, PANEL_URL, OLOBASE_API_URL, SEARCH_ENGINE, OLOBASE_TRUSTED_PROXIES,
# LOGIN_MAX_FAILURES, LOGIN_LOCKOUT_MINUTES, OLOBASE_LOGIN_RATE) and pass
# --yes. COMPOSE_PROJECT_NAME, POSTGRES_HOST_PORT, QLEVER_HOST_PORT and
# QLEVER_SEARCH_HOST_PORT are passed through too (several installations on one
# machine). SEARCH_ENGINE is postgres (default), qlever or opensearch.

set -euo pipefail

cd "$(dirname "$0")"
DEPLOY=deploy
ENV_FILE=$DEPLOY/.env
COMPOSE=(docker compose -f "$DEPLOY/docker-compose.yml")
YES=false
[[ "${1:-}" == "--yes" ]] && YES=true

bold() { printf '\033[1m%s\033[0m\n' "$*"; }
info() { printf '  %s\n' "$*"; }
fail() { printf '\033[31mError:\033[0m %s\n' "$*" >&2; exit 1; }

# ask VAR "Question" "default": keeps an answer given in the environment.
ask() {
  local var=$1 question=$2 default=${3:-} answer
  if [[ -n "${!var:-}" ]]; then return; fi
  if $YES; then printf -v "$var" '%s' "$default"; return; fi
  read -r -p "  $question [${default}]: " answer
  printf -v "$var" '%s' "${answer:-$default}"
}

# ask_number VAR "Question" default min max
ask_number() {
  local var=$1
  while true; do
    ask "$@"
    if [[ "${!var}" =~ ^[0-9]+$ ]] && (( ${!var} >= $4 && ${!var} <= $5 )); then return; fi
    $YES && fail "$var must be a number between $4 and $5."
    info "Enter a number between $4 and $5."
    printf -v "$var" '%s' ""
  done
}

secret() {
  if command -v openssl > /dev/null; then
    openssl rand -hex "$1"
  else
    head -c "$1" /dev/urandom | od -An -tx1 | tr -d ' \n'
  fi
}

# Run with sudo, the file would belong to root, and docker compose could no
# longer read it for the user the folder belongs to.
own_env() {
  if (( EUID == 0 )); then chown --reference="$DEPLOY" "$ENV_FILE" 2> /dev/null || true; fi
}

# ./setup.sh sign-out-everywhere: a new session key; every admin session
# ends at once (sign in again). Static tokens are not affected.
if [[ "${1:-}" == "sign-out-everywhere" ]]; then
  [[ -f "$ENV_FILE" ]] || fail "$ENV_FILE does not exist: run ./setup.sh first."
  grep -q '^OLOBASE_SESSION_SECRET=' "$ENV_FILE" || fail "No OLOBASE_SESSION_SECRET in $ENV_FILE."
  tmp=$(mktemp "$DEPLOY/.env.XXXXXX")
  sed "s/^OLOBASE_SESSION_SECRET=.*/OLOBASE_SESSION_SECRET=$(secret 32)/" "$ENV_FILE" > "$tmp"
  chmod 600 "$tmp"
  mv "$tmp" "$ENV_FILE"
  own_env
  bold "New session key written to $ENV_FILE; restarting olobase"
  "${COMPOSE[@]}" up -d olobase
  info "Every admin session has ended. Sign in again."
  exit 0
fi

# Asks for the admin password (unless OLOBASE_ADMIN_PASSWORD is set).
ask_admin_password() {
  local again
  info "User name: admin. The password is stored only as a hash."
  if [[ -z "${OLOBASE_ADMIN_PASSWORD:-}" ]]; then
    $YES && fail "OLOBASE_ADMIN_PASSWORD is required with --yes."
    while true; do
      read -r -s -p "  Admin password (at least 12 characters): " OLOBASE_ADMIN_PASSWORD; echo
      if (( ${#OLOBASE_ADMIN_PASSWORD} < 12 )); then info "Too short."; continue; fi
      read -r -s -p "  Again: " again; echo
      [[ "$again" == "$OLOBASE_ADMIN_PASSWORD" ]] && break
      info "The passwords do not match."
    done
  fi
  (( ${#OLOBASE_ADMIN_PASSWORD} >= 12 )) || fail "The admin password must be at least 12 characters."
}

# ./setup.sh admin-password: sets or changes the admin password of an
# installation, and adds the session and encryption keys if they are missing.
if [[ "${1:-}" == "admin-password" ]]; then
  [[ -f "$ENV_FILE" ]] || fail "$ENV_FILE does not exist: run ./setup.sh first."
  bold "Admin account"
  ask_admin_password
  HASH=$(printf '%s\n' "$OLOBASE_ADMIN_PASSWORD" \
    | "${COMPOSE[@]}" run --rm --no-deps -T olobase admin-password)
  unset OLOBASE_ADMIN_PASSWORD
  [[ "$HASH" == '$argon2id$'* ]] || fail "Could not hash the password."
  umask 077
  tmp=$(mktemp "$DEPLOY/.env.XXXXXX")
  # Empty settings count as missing.
  grep -Ev '^OLOBASE_(ADMIN_PASSWORD_HASH=|SESSION_SECRET=$|SECRET_KEY=$)' "$ENV_FILE" > "$tmp" || true
  if [[ -s "$tmp" && -n "$(tail -c 1 "$tmp")" ]]; then echo >> "$tmp"; fi
  echo "OLOBASE_ADMIN_PASSWORD_HASH='$HASH'" >> "$tmp"
  grep -q '^OLOBASE_SESSION_SECRET=' "$tmp" || echo "OLOBASE_SESSION_SECRET=$(secret 32)" >> "$tmp"
  if ! grep -q '^OLOBASE_SECRET_KEY=' "$tmp"; then
    echo "OLOBASE_SECRET_KEY=$(secret 32)" >> "$tmp"
    info "New encryption key: client secrets of sign-in providers stored earlier have to be entered again."
  fi
  mv "$tmp" "$ENV_FILE"
  own_env
  bold "Written to $ENV_FILE; restarting olobase"
  "${COMPOSE[@]}" up -d --no-deps olobase
  info "Sign in as admin with the new password."
  exit 0
fi

bold "Olobase setup"
echo

# ---- checks ---------------------------------------------------------------

command -v docker > /dev/null || fail "Docker is not installed (https://docs.docker.com/engine/install/)."
docker compose version > /dev/null 2>&1 || fail "The Docker Compose plugin is missing (docker compose)."
docker info > /dev/null 2>&1 || fail "Docker is not running, or this user may not use it (try sudo, or add the user to the docker group)."

if [[ -f "$ENV_FILE" ]]; then
  fail "$ENV_FILE already exists: this installation is set up.
       Start it with:  ${COMPOSE[*]} up -d
       To set up again from scratch, remove $ENV_FILE and the volumes first
       (${COMPOSE[*]} down -v deletes ALL data)."
fi

PROJECT=${COMPOSE_PROJECT_NAME:-olobase}
if docker volume inspect "${PROJECT}_pgdata" > /dev/null 2>&1; then
  fail "A database volume ${PROJECT}_pgdata already exists (from an earlier run or the
       development setup). Its password would not match the new one.
       Either remove it (${COMPOSE[*]} down -v deletes ALL its data), or choose
       another installation name: COMPOSE_PROJECT_NAME=olobase2 ./setup.sh"
fi

# ---- questions ------------------------------------------------------------

bold "Server"
ask OLOBASE_PORT "Port on this machine" "8080"
ask OLOBASE_BIND "Listen on (127.0.0.1 = this machine only, 0.0.0.0 = network)" "127.0.0.1"
ask OLOBASE_BASE_IRI "Public address, the base of every entity IRI; hard to change later" "http://localhost:${OLOBASE_PORT}"
OLOBASE_BASE_IRI=${OLOBASE_BASE_IRI%/}
[[ "$OLOBASE_BASE_IRI" =~ ^https?://[^[:space:]]+$ ]] || fail "The public address must start with http:// or https://."
echo

bold "Languages"
ask OLOBASE_LANGUAGES "Accepted languages, comma-separated BCP 47 tags (empty = all)" ""
ask OLOBASE_FALLBACK "Fallback chain for labels" "en"
echo

bold "Control panel"
info "A wiki-like web interface for browsing and editing, served by its own container."
ask INSTALL_PANEL "Install the control panel? (yes/no)" "yes"
case "$INSTALL_PANEL" in
  y|Y|yes|Yes|YES) INSTALL_PANEL=true ;;
  *) INSTALL_PANEL=false ;;
esac
if $INSTALL_PANEL; then
  ask PANEL_PORT "Panel port on this machine" "8081"
  PANEL_BIND=${PANEL_BIND:-$OLOBASE_BIND}
  ask PANEL_URL "Panel address as browsers reach it" "http://localhost:${PANEL_PORT}"
  [[ "$PANEL_URL" =~ ^(https?://[^/[:space:]]+)(/[A-Za-z0-9._~/-]*)?$ ]] \
    || fail "The panel address must be like https://panel.example.org or https://example.org/olobase."
  PANEL_ORIGIN=${BASH_REMATCH[1]}
  # https://example.org/olobase: the panel has to know its path.
  PANEL_PATH=${BASH_REMATCH[2]:-}
  PANEL_PATH=${PANEL_PATH%/}
  ask OLOBASE_API_URL "API address as browsers reach it" "http://localhost:${OLOBASE_PORT}"
  # The panel calls the API from the browser: allow its origin.
  OLOBASE_CORS_ORIGINS=${OLOBASE_CORS_ORIGINS:-$PANEL_ORIGIN}
else
  ask OLOBASE_CORS_ORIGINS "Address of a control panel served elsewhere (empty = none)" ""
fi
echo

bold "Search engine"
info "SPARQL always runs on QLever. This is the engine for the search box and"
info "GET /search. You can change it later without losing data."
cat <<'EOF'

                              1) postgres     2) qlever       3) opensearch
                                 (default)       experimental
  --------------------------  --------------  --------------  --------------
  Entities in your project    up to 500,000   millions        millions
  Extra container             none            one             one
  Extra memory                none            0.3 to 2 GB     about 2 GB
  New entries can be found    at once         after ~1 s      after 1 to 5 s
  Finds a rare word *         0.1 s           0.2 to 0.4 s    2 s
  Finds a common word *       3 to 15+ s      0.6 to 3.5 s    2 to 2.5 s

  Words in any order          no              yes             yes
  Inside a word               yes             no              yes
    (tanbul: Istanbul)
  Accents left out            yes             yes             partly
    (zurich: Zürich)
  Finds words with typos      no              no              yes
  Completes words as you type no              yes             no
  "Did you mean ...?"         yes             yes             yes

  The number of entities is a guide, not a limit.
  * Measured with 4 million entities on a laptop.

EOF
while true; do
  ask SEARCH_ENGINE "Search engine (1, 2, 3 or the name)" "1"
  case "$SEARCH_ENGINE" in
    1|postgres|postgresql) SEARCH_ENGINE=postgres; break ;;
    2|qlever) SEARCH_ENGINE=qlever; break ;;
    3|opensearch) SEARCH_ENGINE=opensearch; break ;;
  esac
  $YES && fail "Unknown search engine: $SEARCH_ENGINE (expected postgres, qlever or opensearch)"
  info "Enter 1, 2 or 3."
  SEARCH_ENGINE=
done
info "Search engine: $SEARCH_ENGINE"
echo

bold "Reverse proxy"
info "If olobase runs behind nginx, Caddy, Traefik or a load balancer, list its"
info "addresses so login protection counts the real client (X-Forwarded-For)."
ask OLOBASE_TRUSTED_PROXIES "Trusted proxy addresses or networks, comma-separated (empty = none)" ""
echo

bold "Admin account"
ask_admin_password
echo

bold "Login protection"
info "Guards the admin password against guessing, per client address."
ask_number LOGIN_MAX_FAILURES "Wrong passwords in a row before a lockout" 5 1 100
ask_number LOGIN_LOCKOUT_MINUTES "Lockout length in minutes" 5 1 1440
ask_number OLOBASE_LOGIN_RATE "Login attempts allowed per minute" 10 1 600
echo

# ---- image and hash -------------------------------------------------------

# The ready-made image of this version, or, if it cannot be downloaded, one
# built here from the source.
get_image() {
  COMPOSE_PROJECT_NAME=$PROJECT "${COMPOSE[@]}" --profile panel pull "$1" && return
  info "The image cannot be downloaded: building it here (this can take several minutes)."
  COMPOSE_PROJECT_NAME=$PROJECT "${COMPOSE[@]}" --profile panel build "$1"
}
bold "Downloading the olobase image"
get_image olobase
if $INSTALL_PANEL; then
  bold "Downloading the control panel image"
  get_image panel
fi
HASH=$(printf '%s\n' "$OLOBASE_ADMIN_PASSWORD" \
  | COMPOSE_PROJECT_NAME=$PROJECT "${COMPOSE[@]}" run --rm --no-deps -T olobase admin-password)
unset OLOBASE_ADMIN_PASSWORD again
[[ "$HASH" == '$argon2id$'* ]] || fail "Could not hash the password."

# ---- write deploy/.env ----------------------------------------------------

# Search engine address and key, as the olobase container reaches it.
case "$SEARCH_ENGINE" in
  opensearch) SEARCH_URL=http://opensearch:9200; SEARCH_KEY= ;;
  qlever) SEARCH_URL=http://qlever-search:7019; SEARCH_KEY=$(secret 24) ;;
  *) SEARCH_URL=; SEARCH_KEY= ;;
esac
PROFILES=""
if $INSTALL_PANEL; then PROFILES=panel; fi
case "$SEARCH_ENGINE" in
  postgres) ;;
  qlever) PROFILES=${PROFILES:+$PROFILES,}qlever-search ;;
  *) PROFILES=${PROFILES:+$PROFILES,}$SEARCH_ENGINE ;;
esac
umask 077
cat > "$ENV_FILE" <<EOF
# Written by setup.sh on $(date -u +%Y-%m-%dT%H:%M:%SZ). Contains secrets: keep it private.
# Values in single quotes are taken literally by docker compose.
COMPOSE_PROJECT_NAME=$PROJECT

OLOBASE_PORT=$OLOBASE_PORT
OLOBASE_BIND=$OLOBASE_BIND
OLOBASE_BASE_IRI=$OLOBASE_BASE_IRI
OLOBASE_LANGUAGES=$OLOBASE_LANGUAGES
OLOBASE_FALLBACK=$OLOBASE_FALLBACK
# Keys of the properties that say what an item is and what a type is a subtype
# of. Choose them before the first schema: later, existing data keeps the old one.
OLOBASE_TYPE_PROPERTY=${OLOBASE_TYPE_PROPERTY:-instance_of}
OLOBASE_SUBTYPE_PROPERTY=${OLOBASE_SUBTYPE_PROPERTY:-subclass_of}
OLOBASE_CORS_ORIGINS=$OLOBASE_CORS_ORIGINS
OLOBASE_TRUSTED_PROXIES=$OLOBASE_TRUSTED_PROXIES
COMPOSE_PROFILES=$PROFILES
$( $INSTALL_PANEL && printf 'PANEL_PORT=%s\nPANEL_BIND=%s\nOLOBASE_PANEL_PATH=%s\nOLOBASE_API_URL=%s\n' "$PANEL_PORT" "$PANEL_BIND" "$PANEL_PATH" "$OLOBASE_API_URL" )
OLOBASE_SEARCH=$SEARCH_ENGINE
OLOBASE_SEARCH_URL=$SEARCH_URL
OLOBASE_SEARCH_KEY=$SEARCH_KEY
${PANEL_SOURCE:+PANEL_SOURCE=$PANEL_SOURCE}
${POSTGRES_HOST_PORT:+POSTGRES_HOST_PORT=$POSTGRES_HOST_PORT}
${QLEVER_HOST_PORT:+QLEVER_HOST_PORT=$QLEVER_HOST_PORT}
${QLEVER_SEARCH_HOST_PORT:+QLEVER_SEARCH_HOST_PORT=$QLEVER_SEARCH_HOST_PORT}

# Admin account. New password: ./setup.sh admin-password
OLOBASE_ADMIN_PASSWORD_HASH='$HASH'
OLOBASE_SESSION_SECRET=$(secret 32)
# Encrypts the client secrets of sign-in providers in the database. Keep it:
# without it, stored client secrets have to be entered again.
OLOBASE_SECRET_KEY=$(secret 32)
# This server as browsers reach it; sign-in providers send people back here.
OLOBASE_PUBLIC_URL=${OLOBASE_API_URL:-}

# Login protection: lockout after this many wrong passwords in a row,
# for this many seconds; attempts per minute from one address.
OLOBASE_LOGIN_MAX_FAILURES=$LOGIN_MAX_FAILURES
OLOBASE_LOGIN_LOCKOUT=$(( LOGIN_LOCKOUT_MINUTES * 60 ))
OLOBASE_LOGIN_RATE=$OLOBASE_LOGIN_RATE

# Static tokens for scripts and bots, comma-separated (API keys can also be
# created in the control panel: Settings → API keys). Create one with:
#   docker compose -f deploy/docker-compose.yml run --rm --no-deps olobase new-token <name>
# and add the printed name=sha256:... entry here.
OLOBASE_TOKENS=

POSTGRES_PASSWORD=$(secret 24)
OLOBASE_QLEVER_TOKEN=$(secret 24)
EOF
own_env
# umask is not enough where the folder has a default ACL.
chmod 600 "$ENV_FILE"
info "Wrote $ENV_FILE (readable by you only)."
echo

# ---- start ----------------------------------------------------------------

bold "Starting olobase, PostgreSQL and QLever"
"${COMPOSE[@]}" up -d

URL="http://127.0.0.1:${OLOBASE_PORT}"
printf '  Waiting for the server'
for _ in $(seq 1 60); do
  if (exec 3<>"/dev/tcp/127.0.0.1/${OLOBASE_PORT}") 2> /dev/null; then
    if command -v curl > /dev/null && curl -fs "$URL/health" > /dev/null; then break; fi
    command -v curl > /dev/null || break
  fi
  printf '.'; sleep 2
done
echo

if command -v curl > /dev/null && ! curl -fs "$URL/health" > /dev/null; then
  fail "The server did not answer. See the logs: ${COMPOSE[*]} logs olobase"
fi

echo
bold "Olobase is running."
info "API:          $URL   (public address: $OLOBASE_BASE_IRI)"
$INSTALL_PANEL && info "Panel:        $PANEL_URL   (sign in as admin)"
if $INSTALL_PANEL && [[ -n "$PANEL_PATH" ]]; then
  info "              Your reverse proxy must send $PANEL_PATH/ to port $PANEL_PORT, without that path."
fi
info "Health:       $URL/health"
info "SPARQL:       $URL/sparql"
info "Search:       $SEARCH_ENGINE"
info "Admin login:  user admin, the password you chose (POST /auth/login, or the control panel)"
info "Settings:     $ENV_FILE"
info "Stop / start: ${COMPOSE[*]} stop | up -d"
info "Sign out every admin session: ./setup.sh sign-out-everywhere"
