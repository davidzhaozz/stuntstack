#!/usr/bin/env bash
# Installs and starts the local cloud. Safe to run again to update or change settings.
set -euo pipefail
cd "$(dirname "$0")"

usage() {
  cat <<'U'
Usage: bash install.sh [options]

  --provider ollama|bedrock   Which models agents use (asked if left out)
  --ollama-url URL            Default: http://localhost:11434
  --model NAME                Ollama model to use
  --aws-profile NAME          AWS profile for Bedrock
  --aws-region REGION         AWS region for Bedrock
  --with LIST                 Add-ons, such as kafka,opensearch (or: none, all)
  --port PORT                 Default: 4566
  --yes                       Never ask; use the options and defaults, and install Docker if missing
  --no-open                   Do not open the web interface
  --uninstall                 Stop and remove it, asking before deleting data
U
}
say() { printf '%s\n' "$*"; }
step() { printf '\n== %s\n' "$*"; }
die() { printf '\nInstall stopped: %s\n' "$*" >&2; exit 1; }
have() { command -v "$1" >/dev/null 2>&1; }

with='' provider='' url='' model='' profile='' region='' yes='' open_page=1 uninstall='' port="${STUNTSTACK_PORT:-4566}"
while [ $# -gt 0 ]; do
  case "$1" in
    --provider|--ollama-url|--model|--aws-profile|--aws-region|--port|--with)
      [ $# -ge 2 ] || die "$1 needs a value"
      case "$1" in
        --provider) provider=$2 ;; --ollama-url) url=$2 ;; --model) model=$2 ;;
        --aws-profile) profile=$2 ;; --aws-region) region=$2 ;; --port) port=$2 ;; --with) with=$2 ;;
      esac
      shift 2 ;;
    --yes) yes=1; shift ;;
    --no-open) open_page=''; shift ;;
    --uninstall) uninstall=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) usage; die "unknown option $1" ;;
  esac
done
case "$provider" in ''|ollama|bedrock) ;; *) die "--provider must be ollama or bedrock" ;; esac
case "$port" in *[!0-9]*|'') die "--port must be a number" ;; esac
[ -n "$yes" ] || [ -t 0 ] || die "there is no terminal to ask questions in; add --yes"
export STUNTSTACK_PORT=$port

# ask VARIABLE "Question" default
ask() {
  local reply=''
  if [ -z "$yes" ]; then read -r -p "$2 [$3]: " reply || die "no answer given"; fi
  printf -v "$1" '%s' "${reply:-$3}"
}
# confirm "Question" (the default is no, and --yes does not turn it into yes)
confirm() {
  local reply=''
  [ -z "$yes" ] || return 1
  read -r -p "$1 [y/N]: " reply || return 1
  case "$reply" in y|Y|yes|Yes) return 0 ;; *) return 1 ;; esac
}

os=$(uname -s)
case "$os" in Darwin|Linux) ;; *) die "only macOS and Linux are supported so far (on Windows, use WSL 2)" ;; esac
files=compose.yaml
[ "$os" != Linux ] || files=$files:compose.linux.yaml
base_files=$files
# A Bedrock choice made earlier stays until it is changed below.
if grep -q '^COMPOSE_FILE=.*compose.bedrock.yaml' .env 2>/dev/null; then files=$files:compose.bedrock.yaml; fi
export COMPOSE_FILE=$files
compose() { docker compose "$@"; }
# Docker Compose reads .env by itself, so plain "docker compose" commands work too.
save_env() {
  local kept; kept=$(grep -vE '^COMPOSE_(PROFILES|FILE)=' .env 2>/dev/null || true)
  { [ -z "$kept" ] || printf '%s\n' "$kept"; printf 'COMPOSE_PROFILES=%s\nCOMPOSE_FILE=%s\n' "$addons" "$COMPOSE_FILE"; } > .env
}

docker_ready() { docker info >/dev/null 2>&1; }
wait_for_docker() {
  local tries=${DOCKER_WAIT_TRIES:-90}
  while [ "$tries" -gt 0 ]; do docker_ready && return 0; tries=$((tries - 1)); sleep 2; done
  return 1
}
# Installing Docker is required, so here --yes counts as a yes.
agree() { [ -n "$yes" ] || confirm "$1"; }

install_docker() {
  if [ "$os" = Darwin ]; then
    have brew || die "Docker is missing, and so is Homebrew, which is needed to install it. Get Homebrew from https://brew.sh or Docker Desktop from https://docker.com, then run this again."
    agree "Docker is not installed. Install Colima, a free alternative to Docker Desktop, with Homebrew?" || die "Docker is needed"
    brew install colima docker docker-compose
    # The docker command only finds Homebrew's compose once it is linked here.
    mkdir -p "$HOME/.docker/cli-plugins"
    [ -e "$HOME/.docker/cli-plugins/docker-compose" ] || ln -s "$(brew --prefix)/opt/docker-compose/bin/docker-compose" "$HOME/.docker/cli-plugins/docker-compose"
  else
    agree "Docker is not installed. Install it with Docker's official script? This uses sudo." || die "Docker is needed"
    local script; script=$(mktemp)
    curl -fsSL https://get.docker.com -o "$script" || die "could not download Docker's install script"
    sudo sh "$script"; rm -f "$script"
  fi
  hash -r
  have docker || die "Docker was installed, but the docker command cannot be found. Open a new terminal and run this again."
}

start_docker() {
  if [ "$os" = Darwin ]; then
    if [ -d "${DOCKER_APP:-/Applications/Docker.app}" ]; then say "Starting Docker Desktop"; open -gj -a Docker
    elif have colima; then say "Starting Colima"; colima start
    else die "Docker is installed, but there is nothing to run it. Install Colima with 'brew install colima', then run this again."; fi
    wait_for_docker || die "Docker did not start in time. Open it yourself, then run this again."
    return
  fi
  # On Linux it may be running but reserved for root.
  if ! sudo docker info >/dev/null 2>&1; then
    say "Starting Docker"
    if have systemctl; then sudo systemctl enable --now docker; else sudo service docker start; fi
  fi
  docker_ready && return
  say "Using sudo for Docker this time. To avoid that, run: sudo usermod -aG docker $(id -un), then log in again."
  docker() { sudo --preserve-env=STUNTSTACK_PORT,STUNTSTACK_SEED,STUNTSTACK_SEED_DIR,COMPOSE_PROJECT_NAME,COMPOSE_FILE,COMPOSE_PROFILES,HOME docker "$@"; }
  wait_for_docker || die "Docker did not start. Check with: sudo systemctl status docker"
}

step "Checking Docker"
if ! have docker; then
  [ -z "$uninstall" ] || die "Docker is not installed, so there is nothing to remove"
  install_docker
fi
docker_ready || start_docker
docker compose version >/dev/null 2>&1 || die "the Docker Compose plugin is missing. See https://docs.docker.com/compose/install/"
say "Docker is running"

if [ -n "$uninstall" ]; then
  step "Removing"
  if confirm "Also delete all stored data, such as buckets and files?"; then compose --profile '*' down --volumes; else compose --profile '*' down; say "Your data was kept."; fi
  say "Downloaded programs are kept, because other projects may use them. To see their size: docker images"
  say "Removed. The 'local' AWS profile, if you added it, is still in your AWS config."
  exit 0
fi

# name|memory in MB|disk in MB for the program itself|what it stands in for
ADDONS='kafka|700|680|Kafka, for Amazon MSK
opensearch|1200|2000|OpenSearch, for Amazon OpenSearch Service
postgres|100|430|PostgreSQL, for RDS and Aurora
mysql|500|1080|MySQL, for RDS and Aurora
valkey|20|65|Valkey (Redis-compatible), for ElastiCache and MemoryDB
rabbitmq|200|270|RabbitMQ, for Amazon MQ'
addon_names=$(printf '%s\n' "$ADDONS" | cut -d'|' -f1)

# Turns "1 3", "kafka,postgres", "all" or "none" into a comma-separated list of names.
parse_addons() {
  local word name out=''
  case "$1" in all) printf '%s\n' "$addon_names" | paste -sd, -; return ;; none) return ;; esac
  for word in ${1//,/ }; do
    case "$word" in
      *[!0-9]*) name=$(printf '%s\n' "$addon_names" | grep -x -- "$word" || true) ;;
      0) name='' ;;
      *) name=$(printf '%s\n' "$addon_names" | sed -n "${word}p") ;;
    esac
    [ -n "$name" ] || { say "There is no add-on called '$word'" >&2; return 1; }
    case ",$out," in *",$name,"*) ;; *) out="${out:+$out,}$name" ;; esac
  done
  printf '%s' "$out"
}

gb() { awk -v m="$1" 'BEGIN {printf "%.1f GB", m / 1024}'; }
# total COLUMN "names": adds up a column of ADDONS for those names
total() { printf '%s\n' "$ADDONS" | awk -F'|' -v c="$1" -v pick=",$2," 'index(pick, "," $1 ",") {n += $c} END {print n + 0}'; }

# The chosen add-ons whose images still have to be downloaded.
missing_addons() {
  local name image out=''
  for name in ${1//,/ }; do
    image=$(COMPOSE_PROFILES='' compose --profile "$name" config --images | grep -v '^stuntstack:' || true)
    docker image inspect "$image" >/dev/null 2>&1 || out="${out:+$out,}$name"
  done
  printf '%s' "$out"
}

# Explains what the choice costs. Fails if it does not fit, or if the person says no.
accept_addons() {
  local memory need new disk free
  memory=$(( $(docker info --format '{{.MemTotal}}') / 1048576 ))
  need=$(total 2 "$1")
  if [ "$((need + 500))" -gt "$memory" ]; then
    say "Those need about $(gb "$need") of memory, but Docker only has $(gb "$memory"). Choose fewer, or give Docker more memory."; return 1
  fi
  new=$(missing_addons "$1")
  [ -n "$new" ] || return 0
  disk=$(total 3 "$new")
  free=$(df -Pm "${DISK_PATH:-$HOME}" | awk 'NR == 2 {print $4}')
  say
  say "WARNING: this will use a lot more disk space."
  say "  To download:   $new"
  say "  Disk needed:   about $(gb "$disk"), before any data"
  say "  Free now:      $(gb "$free")"
  say "  Memory in use: about $(gb "$need") while they run"
  say "  It keeps growing as your application stores messages, indexes and tables."
  # Leave room for that data, and for the computer itself.
  if [ "$((disk + 5120))" -gt "$free" ]; then say "There is not enough free space: at least 5 GB should be left over."; return 1; fi
  [ -n "$yes" ] || confirm "Download them?"
}

step "Add-ons"
current=$(sed -n 's/^COMPOSE_PROFILES=//p' .env 2>/dev/null || true)
if [ -n "$with" ] || [ -n "$yes" ]; then
  addons=$(parse_addons "${with:-${current:-none}}") || die "--with accepts: $(printf '%s\n' "$addon_names" | paste -sd, -), all, none"
  [ -z "$addons" ] || accept_addons "$addons" || die "no add-ons were downloaded"
else
  say "Does your application need any of these? Each one is a real server running in Docker,"
  say "and takes extra disk space and memory. Most applications need none or one."
  say
  printf '%s\n' "$ADDONS" | awk -F'|' 'BEGIN {printf "     %-11s %8s %8s\n", "", "Disk", "Memory"} {printf "  %d) %-11s %5d MB %5d MB  %s\n", NR, $1, $3, $2, $4}'
  while :; do
    say
    ask choice "Numbers separated by spaces, or all, or none" "${current:-none}"
    addons=$(parse_addons "$choice") || continue
    [ -n "$addons" ] || break
    if accept_addons "$addons"; then break; fi
  done
fi
export COMPOSE_PROFILES=$addons
save_env
say "Add-ons: ${addons:-none}"

# Another program may already use the X-Ray port. If ours is running, it keeps the port it has.
own=$(compose port stuntstack 2000 2>/dev/null || true)
if [ -z "${STUNTSTACK_XRAY_PORT:-}" ] && [ -n "$own" ]; then
  export STUNTSTACK_XRAY_PORT=${own##*:}
elif [ -z "${STUNTSTACK_XRAY_PORT:-}" ] && (exec 3<>/dev/tcp/127.0.0.1/2000) 2>/dev/null; then
  export STUNTSTACK_XRAY_PORT=12000
  say "Port 2000 is in use, so X-Ray traces from your computer go to port 12000: export AWS_XRAY_DAEMON_ADDRESS=127.0.0.1:12000"
fi

step "Building and starting (the first time takes a few minutes)"
compose build --quiet stuntstack
for name in $addon_names; do
  # Stop add-ons that are no longer wanted. Their data is kept in case they come back.
  case ",$addons," in *",$name,"*) ;; *) compose --profile "$name" rm --stop --force "$name" >/dev/null 2>&1 || true ;; esac
done
compose up -d --wait --wait-timeout 300 || { compose ps -a; die "something did not start. See its log with: docker compose logs NAME"; }
base="http://127.0.0.1:$port"
for _ in $(seq 1 60); do curl -fsS -m 2 "$base/_health" >/dev/null 2>&1 && break; sleep 0.5; done
curl -fsS -m 2 "$base/_health" >/dev/null 2>&1 || { compose logs --tail 20; die "it did not start; the log is above"; }
say "Running at $base"

# Small JSON helpers, so nothing extra has to be installed.
quote() { local s=${1//\\/\\\\}; s=${s//\"/\\\"}; printf '"%s"' "$s"; }
nullable() { if [ -n "$1" ]; then quote "$1"; else printf null; fi; }
field() { sed -nE "s/.*\"$1\":\"(([^\"\\\\]|\\\\.)*)\".*/\1/p"; }
api() { curl -sS -m 200 -X "$1" -d "$3" "$base/_console/api/$2"; }

install_ollama() {
  if [ "$os" = Darwin ]; then
    have ollama || { have brew || { say "Download it from https://ollama.com/download"; return; }
      confirm "Install Ollama with Homebrew?" || return 0; brew install ollama; }
    say "Starting Ollama"; brew services start ollama || say "Start it yourself with: ollama serve"
  else
    say "Install it with the instructions at https://ollama.com/download/linux"
    say "Docker also has to be able to reach it: start it with OLLAMA_HOST=0.0.0.0, and keep port 11434 closed to other machines."
    return
  fi
  sleep 3
}

choose_ollama() {
  local result choice names count
  while :; do
    [ -n "$url" ] || ask url "Ollama address" "http://localhost:11434"
    # The check runs from inside the container, which is where calls will come from.
    result=$(api POST model/check "{\"ollama_url\":$(quote "$url")}")
    case "$result" in *'"ok":true'*) break ;; esac
    say; say "Could not use Ollama: $(printf '%s' "$result" | field error)"
    if [ -n "$yes" ]; then
      [ -z "$asked_for_model" ] || die "Ollama is not reachable. Stuntstack is installed and running, but no model is set up."
      say "Continuing without a model. Everything else works; only Bedrock and agents need one."
      say "To add one later, start Ollama and run this again, or use the Models page."
      model=''; return
    fi
    say "  1) Try again"; say "  2) Enter another address"; say "  3) Install or start Ollama on this computer"
    say "  4) Use AWS Bedrock instead"; say "  5) Finish without a model for now"
    ask choice "Choice" 1
    case "$choice" in
      2) url='' ;; 3) install_ollama; url=http://localhost:11434 ;;
      4) provider=bedrock; return ;; 5) model=''; return ;;
    esac
  done
  say "Ollama $(printf '%s' "$result" | field version) is alive"
  names=$(printf '%s' "$result" | grep -o '"name":"[^"]*"' | cut -d'"' -f4 || true)
  if [ -z "$model" ] && [ -n "$names" ]; then
    say "Installed models:"
    printf '%s\n' "$names" | awk '{print "  " NR ") " $0}'
    count=$(printf '%s\n' "$names" | wc -l | tr -d ' ')
    while :; do
      ask choice "Which one" 1
      case "$choice" in *[!0-9]*|'') ;; *) if [ "$choice" -ge 1 ] && [ "$choice" -le "$count" ]; then break; fi ;; esac
      say "Enter a number from 1 to $count"
    done
    model=$(printf '%s\n' "$names" | sed -n "${choice}p")
  elif [ -z "$model" ]; then
    say "No models are installed there."
    if have ollama && confirm "Download qwen3:8b now (about 5 GB)?"; then
      OLLAMA_HOST=$url ollama pull qwen3:8b && model=qwen3:8b
    else
      say "Later, run: ollama pull qwen3:8b, then choose it under Models in the web interface."; return
    fi
  fi
  say "Testing $model with a tool call (loading it can take a minute)"
  result=$(api POST model/test "{\"ollama_url\":$(quote "$url"),\"model\":$(quote "$model")}")
  case "$result" in
    *'"tool_call":true'*) say "It works with tools" ;;
    *'"ok":true'*) say "Warning: it answered without using the tool, so agents may not work well with it." ;;
    *) say "Warning: the test failed: $(printf '%s' "$result" | field error)" ;;
  esac
}

choose_bedrock() {
  [ -n "$profile" ] || ask profile "AWS profile" default
  [ -n "$region" ] || ask region "AWS region" us-east-1
  have aws || { say "The AWS CLI is not installed, so this could not be checked."; return; }
  # An endpoint setting would send these checks to the local emulator instead.
  local real="env -u AWS_ENDPOINT_URL -u AWS_ACCESS_KEY_ID -u AWS_SECRET_ACCESS_KEY -u AWS_SESSION_TOKEN aws --profile $profile --region $region"
  if ! $real sts get-caller-identity --query Arn --output text; then
    say "Warning: that login did not work. For SSO, run: aws sso login --profile $profile"; return
  fi
  if $real bedrock list-foundation-models --query 'length(modelSummaries)' --output text >/dev/null; then
    say "Bedrock is available with this profile"
  else say "Warning: this profile cannot list Bedrock models in $region"; fi
}

step "Models"
keep='' asked_for_model=$provider$url$model
if [ -z "$provider" ] && [ -n "$yes" ]; then
  # Unattended updates leave an existing choice alone.
  if [ -z "$url$model" ]; then
    case "$(api GET model '')" in *'"provider":"bedrock"'*|*'"ollama_model":"'*) keep=1; say "Keeping the current model settings" ;; esac
  fi
  provider=ollama
elif [ -z "$provider" ]; then
  say "Which models should agents use?"
  say "  1) Local Ollama (default)"; say "  2) AWS Bedrock (uses your AWS account, costs money)"
  ask choice "Choice" 1
  case "$choice" in 2) provider=bedrock ;; *) provider=ollama ;; esac
fi
if [ -z "$keep" ]; then
  [ "$provider" = bedrock ] || choose_ollama
  [ "$provider" != bedrock ] || choose_bedrock
  # Your AWS sign-in is only shared with the emulator while Bedrock is the choice.
  if [ "$provider" = bedrock ]; then wanted=$base_files:compose.bedrock.yaml; else wanted=$base_files; fi
  if [ "$wanted" != "$COMPOSE_FILE" ]; then
    export COMPOSE_FILE=$wanted; save_env
    compose up -d --wait --wait-timeout 120 >/dev/null 2>&1 || die "it did not restart. See: docker compose logs stuntstack"
  fi
  change="{\"provider\":\"$provider\""
  if [ "$provider" = bedrock ]; then change="$change,\"aws_profile\":$(nullable "$profile"),\"aws_region\":$(nullable "$region")}"
  else change="$change,\"ollama_url\":$(quote "$url"),\"ollama_model\":$(nullable "$model")}"; fi
  saved=$(api PUT model "$change")
  case "$saved" in *'"error"'*) die "the model settings were refused: $saved" ;; esac
  say "Saved"
fi

step "AWS command line"
if ! have aws; then say "The AWS CLI is not installed, so this step was skipped."
elif aws configure list-profiles 2>/dev/null | grep -qx local && [ "$(aws configure get endpoint_url --profile local 2>/dev/null)" != "$base" ]; then
  say "You already have a profile called 'local' with other settings, so it was left alone."
else
  aws configure set endpoint_url "$base" --profile local
  aws configure set region us-east-1 --profile local
  aws configure set aws_access_key_id test --profile local
  aws configure set aws_secret_access_key test --profile local
  env -u AWS_ENDPOINT_URL -u AWS_ACCESS_KEY_ID -u AWS_SECRET_ACCESS_KEY aws --profile local s3 ls >/dev/null || die "the AWS CLI could not reach $base"
  say "Added a profile called 'local'. Try: aws --profile local s3 ls"
fi

step "Ready"
say "Web interface:  $base/_console/"
say "Your code:      export AWS_ENDPOINT_URL=$base AWS_REGION=us-east-1 AWS_DEFAULT_REGION=us-east-1 AWS_ACCESS_KEY_ID=test AWS_SECRET_ACCESS_KEY=test"
[ -z "$addons" ] || say "Add-ons:        $addons (addresses are on the Add-ons page)"
say "Working today:  S3, DynamoDB, SQS, SNS, EventBridge, Secrets Manager, Parameter Store, KMS, IAM, STS, Lambda, Step Functions, ECS and Fargate, load balancers, API Gateway, CloudFormation (also for CDK and SAM), ECR, CloudWatch Logs, X-Ray, Bedrock models, and AgentCore Runtime, Memory, Gateway and Identity. Other services answer 'NotImplemented' until they are built."
if [ -n "$open_page" ]; then
  if [ "$os" = Darwin ]; then open "$base/_console/"; elif have xdg-open; then xdg-open "$base/_console/" >/dev/null 2>&1 || true; fi
fi
