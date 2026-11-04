#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
ENV_FILE="${1:-$ROOT/.env.local}"

if [[ ! -f "$ENV_FILE" ]]; then
  echo "missing env file: $ENV_FILE" >&2
  exit 2
fi

trim() {
  local value="$1"
  value="${value#"${value%%[![:space:]]*}"}"
  value="${value%"${value##*[![:space:]]}"}"
  printf '%s' "$value"
}

env_error() {
  echo "$ENV_FILE: line $1: $2" >&2
  exit 2
}

# The env file's keys and values, in file order. Every global the reader uses
# starts with _env_, and a key with that prefix is never exported.
_env_keys=()
_env_values=()

# Look NAME up the way Compose does when it expands a value: the environment
# first, then an earlier line of the file. Sets _env_val; returns 1 when NAME
# is set in neither.
env_lookup() {
  local name="$1" i
  if _env_val="$(printenv -- "$name")"; then
    return 0
  fi
  for (( i = ${#_env_keys[@]} - 1; i >= 0; i-- )); do
    if [[ "${_env_keys[i]}" == "$name" ]]; then
      _env_val="${_env_values[i]}"
      return 0
    fi
  done
  return 1
}

warn_unset() {
  echo "warning: $ENV_FILE: line $1: \"$2\" is not set; it expands to a blank string" >&2
}

# The escape a backslash makes of $1 inside double quotes, into _env_text.
dq_escape() {
  case "$1" in
    n) _env_text=$'\n' ;;
    r) _env_text=$'\r' ;;
    t) _env_text=$'\t' ;;
    '"' | "\\" | '$') _env_text="$1" ;;
    *) _env_text="\\$1" ;;
  esac
}

# Expand the '$' at offset $3 of $2, on line $1: '$$', $NAME, ${NAME} and
# ${NAME:-word}, ${NAME-word}, ${NAME:+word}, ${NAME+word}, ${NAME:?word} and
# ${NAME?word}, the word expanded in turn, with double-quote escapes when $4 is
# "dq". A '$' that starts none of these is kept. An unset NAME expands to
# nothing, with Compose's warning. Sets _env_text to the expansion and _env_len
# to the characters it replaces.
expand_one() {
  local lineno="$1" rest="${2:$3}" mode="${4:-}" name j depth c tail colon op word val found
  _env_len=1
  _env_text='$'
  if [[ "$rest" == '$$'* ]]; then
    _env_len=2
    return
  fi
  if [[ "$rest" =~ ^\$([A-Za-z_][A-Za-z0-9_]*) ]]; then
    name="${BASH_REMATCH[1]}"
    _env_len=${#BASH_REMATCH[0]}
    if env_lookup "$name"; then
      _env_text="$_env_val"
    else
      warn_unset "$lineno" "$name"
      _env_text=""
    fi
    return
  fi
  if [[ ! "$rest" =~ ^\$\{([A-Za-z_][A-Za-z0-9_]*) ]]; then
    return
  fi
  name="${BASH_REMATCH[1]}"
  j=${#BASH_REMATCH[0]}
  depth=1
  while (( j < ${#rest} )); do
    c="${rest:j:1}"
    if [[ "$c" == "{" ]]; then
      depth=$((depth + 1))
    elif [[ "$c" == "}" ]]; then
      depth=$((depth - 1))
      if (( depth == 0 )); then
        break
      fi
    fi
    j=$((j + 1))
  done
  if (( depth != 0 )); then
    return
  fi
  tail="${rest:${#name}+2:j-${#name}-2}"
  found=false
  val=""
  if env_lookup "$name"; then
    found=true
    val="$_env_val"
  fi
  if [[ -z "$tail" ]]; then
    if [[ "$found" != true ]]; then
      warn_unset "$lineno" "$name"
    fi
    _env_text="$val"
  elif [[ "$tail" =~ ^(:?)([-+?])(.*)$ ]]; then
    colon="${BASH_REMATCH[1]}"
    op="${BASH_REMATCH[2]}"
    word="${BASH_REMATCH[3]}"
    if [[ -n "$colon" && -z "$val" ]]; then
      found=false
    fi
    case "$op" in
      -)
        if [[ "$found" == true ]]; then
          _env_text="$val"
        else
          expand_string "$lineno" "$word" "$mode"
          _env_text="$_env_out"
        fi
        ;;
      +)
        _env_text=""
        if [[ "$found" == true ]]; then
          expand_string "$lineno" "$word" "$mode"
          _env_text="$_env_out"
        fi
        ;;
      \?)
        if [[ "$found" != true ]]; then
          env_error "$lineno" "required variable $name is missing a value: $word"
        fi
        _env_text="$val"
        ;;
    esac
  else
    return
  fi
  _env_len=$((j + 1))
}

# Expand every '$' in $2, on line $1, into _env_out, reading double-quote
# escapes too when $3 is "dq".
expand_string() {
  local lineno="$1" s="$2" mode="${3:-}" out="" i=0
  while (( i < ${#s} )); do
    if [[ "$mode" == dq && "${s:i:1}" == "\\" ]] && (( i + 1 < ${#s} )); then
      dq_escape "${s:i+1:1}"
      out+="$_env_text"
      i=$((i + 2))
    elif [[ "${s:i:1}" == '$' ]]; then
      expand_one "$lineno" "$s" "$i" "$mode"
      out+="$_env_text"
      i=$((i + _env_len))
    else
      out+="${s:i:1}"
      i=$((i + 1))
    fi
  done
  _env_out="$out"
}

# Read the env file the way Docker Compose's env_file does, so the backup gets
# the values the server gets, and never run it as shell code. Blank lines and
# '#' comments are skipped, 'export ' in front of a key is allowed, and a key
# ends at '=' or ':'. An unquoted value runs to the end of the line, less a
# ' #' comment and surrounding blanks. A single-quoted value is literal but for
# \'. A double-quoted value reads \n, \r, \t, \", \\ and \$ as escapes. Either
# quoted value may span lines. Unquoted and double-quoted values expand '$' as
# expand_one describes. A key without a value leaves the environment's value.
# A value from the file replaces the same name in the environment; a key that
# is no shell name, such as A.B, is skipped.
load_env_file() {
  local line key raw value c next i quote closed lineno=0
  while IFS= read -r line || [[ -n "$line" ]]; do
    lineno=$((lineno + 1))
    line="${line%$'\r'}"
    line="${line#"${line%%[![:space:]]*}"}"
    if [[ -z "$line" || "$line" == \#* ]]; then
      continue
    fi
    if [[ "$line" =~ ^export[[:space:]]+([^[:space:]].*)$ ]]; then
      line="${BASH_REMATCH[1]}"
    fi
    if [[ "$line" =~ ^[A-Za-z0-9_.-]+[[:space:]]*$ ]]; then
      continue
    fi
    if [[ ! "$line" =~ ^([A-Za-z0-9_.-]+)[[:space:]]*[=:][[:space:]]*(.*)$ ]]; then
      env_error "$lineno" "expected KEY=VALUE"
    fi
    key="${BASH_REMATCH[1]}"
    raw="${BASH_REMATCH[2]}"
    case "$raw" in
      \'* | \"*)
        quote="${raw:0:1}"
        value=""
        closed=false
        i=1
        while true; do
          while (( i < ${#raw} )); do
            c="${raw:i:1}"
            if [[ "$c" == "$quote" ]]; then
              closed=true
              break
            fi
            if [[ "$c" == "\\" ]] && (( i + 1 < ${#raw} )); then
              next="${raw:i+1:1}"
              if [[ "$quote" == "'" ]]; then
                case "$next" in
                  "'") value+="'" ;;
                  *) value+="\\$next" ;;
                esac
              else
                dq_escape "$next"
                value+="$_env_text"
              fi
              i=$((i + 2))
              continue
            fi
            if [[ "$c" == '$' && "$quote" == '"' ]]; then
              expand_one "$lineno" "$raw" "$i" dq
              value+="$_env_text"
              i=$((i + _env_len))
              continue
            fi
            value+="$c"
            i=$((i + 1))
          done
          if [[ "$closed" == true ]]; then
            break
          fi
          # A quoted value goes on to the next line.
          if ! { IFS= read -r line || [[ -n "$line" ]]; }; then
            break
          fi
          lineno=$((lineno + 1))
          value+=$'\n'
          raw="${line%$'\r'}"
          i=0
        done
        if [[ "$closed" != true ]]; then
          env_error "$lineno" "$key has no closing quote"
        fi
        ;;
      *)
        expand_string "$lineno" "$(trim "${raw%% #*}")"
        value="$_env_out"
        ;;
    esac
    _env_keys+=("$key")
    _env_values+=("$value")
  done < "$ENV_FILE"
}
load_env_file
for _env_i in "${!_env_keys[@]}"; do
  if [[ "${_env_keys[_env_i]}" =~ ^[A-Za-z_][A-Za-z0-9_]*$ &&
        "${_env_keys[_env_i]}" != _env_* ]] &&
     ( export "${_env_keys[_env_i]}=" ) 2>/dev/null; then
    export "${_env_keys[_env_i]}=${_env_values[_env_i]}"
  fi
done

need() {
  local name="$1"
  if [[ -z "${!name:-}" ]]; then
    echo "missing $name in $ENV_FILE" >&2
    exit 2
  fi
}

for name in \
  DOCKTORNET_NPM_URL \
  DOCKTORNET_NPM_USER \
  DOCKTORNET_NPM_PASSWORD \
  DOCKTORNET_CF_API_TOKEN \
  DOCKTORNET_CF_ZONE_ID
do
  need "$name"
done

# The managed zones: the default zone, then each one in
# DOCKTORNET_CF_EXTRA_ZONE_IDS (comma-separated, blanks ignored), read the way
# the server reads them. A zone ID names a directory, so it may hold only
# letters, digits, '-' and '_'.
zone_ids=()
add_zone_id() {
  local id="$1"
  local seen
  if [[ ! "$id" =~ ^[A-Za-z0-9_-]+$ ]]; then
    echo "Cloudflare zone ID '$id' may hold only letters, digits, '-' and '_'" >&2
    exit 2
  fi
  for seen in "${zone_ids[@]}"; do
    if [[ "$seen" == "$id" ]]; then
      echo "Cloudflare zone ID '$id' is configured twice in DOCKTORNET_CF_ZONE_ID and DOCKTORNET_CF_EXTRA_ZONE_IDS" >&2
      exit 2
    fi
  done
  zone_ids+=("$id")
}
add_zone_id "$(trim "$DOCKTORNET_CF_ZONE_ID")"
IFS=',' read -r -a extra_zone_ids <<<"${DOCKTORNET_CF_EXTRA_ZONE_IDS:-}"
for id in "${extra_zone_ids[@]}"; do
  id="$(trim "$id")"
  if [[ -n "$id" ]]; then
    add_zone_id "$id"
  fi
done

# Optional settings, from the env file or the environment.
backup_root="${DOCKTORNET_BACKUP_DIR:-$ROOT/docktornet-backups}"
server_container="${DOCKTORNET_BACKUP_SERVER_CONTAINER:-docktornet-server}"
gatus_dir="${DOCKTORNET_BACKUP_GATUS_DIR:-/etc/gatus/config.d}"
for name in DOCKTORNET_BACKUP_DIR DOCKTORNET_BACKUP_GATUS_DIR; do
  if [[ "${!name:-}" == "~"* ]]; then
    echo "$name starts with '~', which is not expanded; write the full path" >&2
    exit 2
  fi
done
keep="${DOCKTORNET_BACKUP_KEEP:-14}"
cf_api="${DOCKTORNET_CF_API_URL:-https://api.cloudflare.com/client/v4}"
cf_api="${cf_api%/}"

if [[ ! "$keep" =~ ^[1-9][0-9]*$ ]]; then
  echo "DOCKTORNET_BACKUP_KEEP must be a whole number of at least 1, got '$keep'" >&2
  exit 2
fi
if [[ ! -d "$gatus_dir" ]]; then
  echo "Gatus config dir not found: $gatus_dir (set DOCKTORNET_BACKUP_GATUS_DIR)" >&2
  exit 2
fi

for tool in curl jq docker tar; do
  command -v "$tool" >/dev/null || { echo "$tool is required" >&2; exit 2; }
done

# The backup is written to <stamp>.partial and renamed to <stamp> only once
# every part has succeeded, so retention never counts a failed run.
stamp="$(date -u +%Y%m%dT%H%M%SZ)"
final="$backup_root/$stamp"
out="$final.partial"
mkdir -p "$backup_root"
if [[ -e "$final" ]]; then
  echo "backup already exists: $final" >&2
  exit 1
fi
mkdir "$out"
mkdir "$out/npm" "$out/cloudflare"

complete=false
on_exit() {
  if [[ "$complete" != true ]]; then
    echo "backup FAILED; incomplete files left in $out" >&2
  fi
}
trap on_exit EXIT

echo "writing backup to $out"

npm_token="$(
  jq -n \
    --arg identity "$DOCKTORNET_NPM_USER" \
    --arg secret "$DOCKTORNET_NPM_PASSWORD" \
    '{identity:$identity, secret:$secret}' |
  curl -fsS "$DOCKTORNET_NPM_URL/api/tokens" \
    -H "Content-Type: application/json" \
    --data-binary @- |
  jq -r ".token"
)"

if [[ -z "$npm_token" || "$npm_token" == "null" ]]; then
  echo "NPM token request did not return a token" >&2
  exit 1
fi

npm_get() {
  local path="$1"
  local file="$2"
  curl -fsS "$DOCKTORNET_NPM_URL$path" \
    -H "Authorization: Bearer $npm_token" |
    jq "." > "$out/npm/$file"
}

npm_get "/api/nginx/proxy-hosts" "proxy-hosts.json"
npm_get "/api/nginx/certificates" "certificates.json"
npm_get "/api/nginx/redirection-hosts" "redirection-hosts.json"
npm_get "/api/nginx/dead-hosts" "dead-hosts.json"
npm_get "/api/nginx/streams" "streams.json"
npm_get "/api/nginx/access-lists" "access-lists.json"
npm_get "/api/settings" "settings.json"

cf_get() {
  local path="$1"
  local dest="$2"
  curl -fsS "$cf_api$path" \
    -H "Authorization: Bearer $DOCKTORNET_CF_API_TOKEN" |
    jq "." > "$dest"
}

cf_get "/user/tokens/verify" "$out/cloudflare/token-verify.json"

# Each zone goes to cloudflare/zones/<zone ID>/: the zone itself (its name
# included), its settings and every DNS record in it.
backup_zone() {
  local zone_id="$1"
  local dir="$out/cloudflare/zones/$zone_id"
  local settings_tmp="$dir/zone-settings.json.tmp"
  local settings_code page all body total_pages
  mkdir -p "$dir"

  cf_get "/zones/$zone_id" "$dir/zone.json"

  settings_code="$(
    curl -sS -w '%{http_code}' \
      -o "$settings_tmp" \
      "$cf_api/zones/$zone_id/settings" \
      -H "Authorization: Bearer $DOCKTORNET_CF_API_TOKEN"
  )"
  if [[ "$settings_code" == 2* ]]; then
    jq "." "$settings_tmp" > "$dir/zone-settings.json"
    rm -f "$settings_tmp"
  elif [[ "$settings_code" == "403" ]]; then
    rm -f "$settings_tmp"
    echo "warning: Cloudflare zone settings backup for zone $zone_id skipped because the endpoint returned 403; continuing" >&2
  else
    rm -f "$settings_tmp"
    echo "Cloudflare zone settings backup for zone $zone_id failed with HTTP $settings_code" >&2
    exit 1
  fi

  page=1
  all="$dir/dns-records.jsonl"
  : > "$all"
  while true; do
    body="$(
      curl -fsS "$cf_api/zones/$zone_id/dns_records?per_page=100&page=$page" \
        -H "Authorization: Bearer $DOCKTORNET_CF_API_TOKEN"
    )"
    jq -c ".result[]" <<<"$body" >> "$all"
    total_pages="$(jq -r ".result_info.total_pages" <<<"$body")"
    if [[ "$page" -ge "$total_pages" ]]; then
      break
    fi
    page=$((page + 1))
  done
  jq -s "." "$all" > "$dir/dns-records.json"
  rm "$all"
}

for zone_id in "${zone_ids[@]}"; do
  backup_zone "$zone_id"
done

# The server image has no shell or sqlite3, so the server binary takes the
# copy itself and writes it to stdout.
docker exec -i "$server_container" docktornet-server backup > "$out/docktornet.db"
if [[ "$(head -c 15 "$out/docktornet.db")" != "SQLite format 3" ]]; then
  echo "the database backup from $server_container is not a SQLite database" >&2
  exit 1
fi

# The server may replace a file while tar reads the directory. GNU tar then
# exits 1, and the archive still holds each file whole, old or new, because
# the server writes every file to a temporary name and renames it into place.
tar_status=0
tar -czf "$out/gatus-config.tar.gz" -C "$gatus_dir" . || tar_status=$?
if (( tar_status > 1 )); then
  echo "archiving $gatus_dir failed with tar exit $tar_status" >&2
  exit 1
fi

mv "$out" "$final"
complete=true
find "$final" -maxdepth 4 -type f -print | sort
echo "backup complete: $final"

# Retention: keep the newest $keep stamped directories. Only names in the
# stamp format are counted or deleted; the stamp sorts by time.
stamps=()
shopt -s nullglob
for dir in "$backup_root"/*/; do
  dir="${dir%/}"
  name="${dir##*/}"
  if [[ "$name" =~ ^[0-9]{8}T[0-9]{6}Z$ && ! -L "$dir" ]]; then
    stamps+=("$name")
  fi
done
shopt -u nullglob
if (( ${#stamps[@]} > 0 )); then
  mapfile -t stamps < <(printf '%s\n' "${stamps[@]}" | LC_ALL=C sort)
fi
excess=$(( ${#stamps[@]} - keep ))
for (( i = 0; i < excess; i++ )); do
  rm -rf -- "${backup_root:?}/${stamps[i]}"
  echo "pruned $backup_root/${stamps[i]}"
done
