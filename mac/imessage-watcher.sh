#!/usr/bin/env bash
#
# Watch the photobooth outbox folder (a Samba share mounted from the Linux
# booth) and deliver each queued photo to its phone number through the macOS
# Messages app over iMessage.
#
# Job protocol (written by the booth — see src/outbox.rs):
#   <id>.png     the composite image
#   <id>.phone   a text file whose first line is the destination number; it is
#                renamed into place only AFTER the .png is fully written, so the
#                presence of a .phone file means the whole job is ready.
#
# For each <id>.phone we send <id>.png to that number, then move both files into
# sent/ (or failed/ on error) so they are processed exactly once.
#
# Configuration (environment variables):
#   PHOTOBOOTH_OUTBOX         outbox folder to watch   (default: /Volumes/outbox)
#   PHOTOBOOTH_POLL_SECONDS   poll interval in seconds (default: 3)
#   PHOTOBOOTH_GREETING       text sent after the image ("" to send no text)
#   PHOTOBOOTH_SEND_ATTEMPTS  send tries before failing the job (default: 3)
#   PHOTOBOOTH_SEND_RETRY_SECONDS  wait between send attempts (default: 5)
#
# Optional AI caption (a local vision model comments on each photo, sent as an
# extra text after the image and greeting — best-effort, a failure here never
# blocks the photo):
#   PHOTOBOOTH_LLM_ENABLED        1 to enable, 0 to disable        (default: 1)
#   PHOTOBOOTH_LLM_URL            OpenAI-compatible chat endpoint
#                                 (default: http://localhost:1234/v1/chat/completions)
#   PHOTOBOOTH_LLM_MODEL          model name to request    (default: google/gemma-4-31b)
#   PHOTOBOOTH_LLM_SYSTEM_PROMPT  system prompt for the caption (see default below)
#   PHOTOBOOTH_LLM_TIMEOUT        seconds to wait on the model  (default: 60)
# The list of user prompts the model is given (one is picked at random per
# photo) is the LLM_PROMPTS array defined in this script — edit it there.
#
# Staying awake:
#   This script re-execs itself under `caffeinate` so the Mac won't idle-sleep
#   while the loop runs. Keep it on AC power for long events.

set -uo pipefail

# One-shot caption self-test (no outbox, no iMessage, no caffeinate):
#   PHOTOBOOTH_CAPTION_TEST=~/Downloads/photo.jpg ./mac/imessage-watcher.sh
# Runs the AI caption on that one image, prints the result, and exits. Handy for
# trying out LLM_PROMPTS and the system prompt without sending anything.
CAPTION_TEST="${PHOTOBOOTH_CAPTION_TEST:-}"

# Re-exec under caffeinate so idle/display/disk/system sleep is held off while
# the loop runs. Skipped for the caption self-test, which is a quick one-shot.
if [[ -z "$CAPTION_TEST" && "${PHOTOBOOTH_CAFFEINATED:-}" != "1" ]]; then
	exec env PHOTOBOOTH_CAFFEINATED=1 caffeinate -dimsu "$0" "$@"
fi

OUTBOX="${PHOTOBOOTH_OUTBOX:-/Volumes/outbox}"

# A URL (e.g. smb://host/outbox) is not a filesystem path — the shell tools below
# would silently create literal "smb:" junk dirs and watch an empty path. Mount
# the share first and point at the mount, e.g. /Volumes/outbox.
if [[ "$OUTBOX" == *://* ]]; then
	echo "ERROR: PHOTOBOOTH_OUTBOX looks like a URL ($OUTBOX). Mount the share first and point at the mount path, e.g. /Volumes/outbox" >&2
	exit 1
fi
POLL_SECONDS="${PHOTOBOOTH_POLL_SECONDS:-3}"
GREETING="${PHOTOBOOTH_GREETING:-Thanks for visiting the photobooth! Here is your photo 📸}"

# How many times to attempt the Messages send before giving up and moving the
# job to failed/, and how long to wait between attempts. The send can fail
# transiently (Messages not ready, buddy lookup hiccup, AppleScript timeout);
# retrying usually clears it.
SEND_ATTEMPTS="${PHOTOBOOTH_SEND_ATTEMPTS:-3}"
SEND_RETRY_SECONDS="${PHOTOBOOTH_SEND_RETRY_SECONDS:-5}"

# --- Optional AI caption ----------------------------------------------------
# A local vision model looks at each photo and writes a short line that we send
# as its own text, after the image and greeting. Entirely
# best-effort: if disabled, unreachable, or it returns nothing, the photo still
# goes out exactly as before.
LLM_ENABLED="${PHOTOBOOTH_LLM_ENABLED:-1}"
LLM_URL="${PHOTOBOOTH_LLM_URL:-http://localhost:1234/v1/chat/completions}"
LLM_MODEL="${PHOTOBOOTH_LLM_MODEL:-google/gemma-4-26b-a4b-qat}"
LLM_TIMEOUT="${PHOTOBOOTH_LLM_TIMEOUT:-60}"

# The system prompt sets the model's voice/role. Override with
# PHOTOBOOTH_LLM_SYSTEM_PROMPT, or edit the default here.
# NOTE: avoid apostrophes/single quotes in this default — bash interprets quote
# characters inside a ${VAR:-default} word even within double quotes, which
# breaks parsing. (An override via PHOTOBOOTH_LLM_SYSTEM_PROMPT has no such limit.)
LLM_SYSTEM_PROMPT="${PHOTOBOOTH_LLM_SYSTEM_PROMPT:-You are a witty, warm photobooth host. You are shown a photobooth picture of the guests. Reply with a response incorporating the task using the image as context. The wackier the response the better! It is Hannah and Johns Wedding today! The people in the image are not necessarily Hannah and John, they are wedding guests. Keep it kind and fun, no hashtags, no quotation marks, at most one emoji.}"

# The user prompts the model is given alongside the image. One is picked at
# random per photo, so the captions vary. Edit / add / remove freely.
LLM_PROMPTS=(
	"Write a haiku about moving to Rwanda or Africa, Hannah and John."
	"Write a warm, witty one-liner to send with this photo."
	"Acting as a fun secret agent, write a short fun wedding party mission for the guests in this photo to do at the party."
	"Pick one person from the photo and write a fun, light-hearted roast about them."
	"Write a compliment to the people in this photo, compare them to a celebrity at the Oscars!"
)

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SENDER="$SCRIPT_DIR/send-imessage.applescript"

# Local staging dir for images about to be sent. MUST be a location Messages is
# allowed to read — ~/Pictures works; network shares and arbitrary temp paths do
# not (the native send silently fails to attach). Images are also converted to
# JPG here, which Messages attaches more reliably than PNG.
STAGE_DIR="${PHOTOBOOTH_STAGE_DIR:-$HOME/Pictures/photobooth-staging}"

log() { printf '%s  %s\n' "$(date '+%Y-%m-%d %H:%M:%S')" "$*"; }

# Send one item (a text or a file) to a buddy, retrying transient failures.
# Usage: send_with_retry <phone> <text|file> <payload> <label-for-logs>
# Returns 0 once a send succeeds; non-zero if every attempt fails, with the
# last error left in LAST_SEND_ERR for the caller to log.
LAST_SEND_ERR=""
send_with_retry() {
	local phone="$1" kind="$2" payload="$3" label="$4"
	local err rc attempt
	for (( attempt = 1; attempt <= SEND_ATTEMPTS; attempt++ )); do
		err="$(osascript "$SENDER" "$phone" "$kind" "$payload" 2>&1 >/dev/null)"
		rc=$?
		if [[ $rc -eq 0 ]]; then
			return 0
		fi
		log "RETRY $label: send failed (attempt $attempt/$SEND_ATTEMPTS): ${err:-osascript error}"
		if (( attempt < SEND_ATTEMPTS )); then
			sleep "$SEND_RETRY_SECONDS"
		fi
	done
	LAST_SEND_ERR="${err:-osascript error}"
	return 1
}

# Ask the local vision model for a one-line caption about a photo.
# Usage: generate_comment <jpg-path> <label-for-logs> <prompt>
# Sets GENERATED_COMMENT to the model's line (trimmed), or "" if disabled, the
# model is unreachable, or it returns nothing. Never fails the caller — the
# caption is a nice-to-have, so any problem just yields an empty comment.
# The prompt is chosen by the caller (in the main shell) rather than here:
# this function runs in a background subshell, and bash 3.2 reseeds $RANDOM
# per-subshell from the PID, so picking it here would repeat the same prompt.
GENERATED_COMMENT=""
generate_comment() {
	local img="$1" label="$2" prompt="$3"
	GENERATED_COMMENT=""
	[[ "$LLM_ENABLED" == "1" ]] || return 0

	# Build the request body in a temp file. The base64 image is large, so we
	# keep it out of argv (jq --rawfile, curl -d @file) to avoid ARG_MAX limits.
	local b64_file="$img.b64" req_file="$img.req" resp
	{ printf 'data:image/jpeg;base64,'; base64 < "$img" | tr -d '\n'; } > "$b64_file" 2>/dev/null || {
		log "WARN $label: could not base64-encode image for caption; skipping"
		rm -f "$b64_file"; return 0
	}
	jq -n \
		--arg model "$LLM_MODEL" \
		--arg sys "$LLM_SYSTEM_PROMPT" \
		--arg prompt "$prompt" \
		--rawfile img "$b64_file" \
		'{model: $model,
		  messages: [
		    {role: "system", content: $sys},
		    {role: "user", content: [
		      {type: "text", text: $prompt},
		      {type: "image_url", image_url: {url: $img}}
		    ]}
		  ]}' > "$req_file" 2>/dev/null
	rm -f "$b64_file"

	resp="$(curl -sS --max-time "$LLM_TIMEOUT" \
		-H 'Content-Type: application/json' \
		--data @"$req_file" "$LLM_URL" 2>&1)"
	local rc=$?
	rm -f "$req_file"
	if [[ $rc -ne 0 ]]; then
		log "WARN $label: caption model request failed (rc=$rc): ${resp:-no response}; skipping"
		return 0
	fi

	# OpenAI-compatible shape: .choices[0].message.content
	local content
	content="$(printf '%s' "$resp" | jq -r '.choices[0].message.content // empty' 2>/dev/null)"
	# Trim leading/trailing whitespace and surrounding quotes the model may add.
	content="$(printf '%s' "$content" | sed -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//' -e 's/^"//' -e 's/"$//')"
	if [[ -z "$content" ]]; then
		log "WARN $label: caption model returned no usable text; skipping"
		return 0
	fi
	GENERATED_COMMENT="$content"
}

# Run the one-shot caption self-test and exit, before any outbox/sender setup so
# it works without the share mounted or Messages configured.
if [[ -n "$CAPTION_TEST" ]]; then
	if [[ ! -f "$CAPTION_TEST" ]]; then
		log "ERROR: PHOTOBOOTH_CAPTION_TEST image not found: $CAPTION_TEST"
		exit 1
	fi
	if ! command -v jq >/dev/null 2>&1; then
		log "ERROR: jq is required for captions but was not found"
		exit 1
	fi
	log "caption test: $CAPTION_TEST  (model=$LLM_MODEL, url=$LLM_URL)"
	generate_comment "$CAPTION_TEST" "test" "${LLM_PROMPTS[RANDOM % ${#LLM_PROMPTS[@]}]}"
	if [[ -n "$GENERATED_COMMENT" ]]; then
		log "CAPTION: $GENERATED_COMMENT"
		exit 0
	fi
	log "no caption produced (see any WARN above)"
	exit 1
fi

if [[ ! -f "$SENDER" ]]; then
	log "ERROR: sender script not found at $SENDER"
	exit 1
fi

# The AI caption builds/parses JSON with jq. If it's missing, don't fail the
# whole watcher — just disable captions and carry on sending photos.
if [[ "$LLM_ENABLED" == "1" ]] && ! command -v jq >/dev/null 2>&1; then
	log "WARN: jq not found; AI captions disabled (install jq to enable)"
	LLM_ENABLED=0
fi

mkdir -p "$OUTBOX/sent" "$OUTBOX/failed" || {
	log "ERROR: cannot create sent/ and failed/ under $OUTBOX (is the share mounted?)"
	exit 1
}
mkdir -p "$STAGE_DIR" || {
	log "ERROR: cannot create staging dir $STAGE_DIR"
	exit 1
}

process_one() {
	local phone_file="$1"
	local base img phone
	base="$(basename "$phone_file" .phone)"
	img="$OUTBOX/$base.jpg"
	phone="$(head -n1 "$phone_file" | tr -d '[:space:]')"

	if [[ -z "$phone" ]]; then
		log "SKIP $base: empty phone number"
		mv -f "$phone_file" "$OUTBOX/failed/" 2>/dev/null
		return
	fi
	if [[ ! -f "$img" ]]; then
		# .phone exists but image missing — shouldn't happen given the write
		# order, but never delete a number we can't fulfil.
		log "WAIT $base: image $base.jpg not present yet"
		return
	fi

	# Messages can't attach a file straight off the network share, so stage a
	# copy under ~/Pictures (a location Messages is allowed to read). The booth
	# already produces JPG, so no conversion is needed.
	#
	# Copy to a temp name first, then verify the staged copy is complete (same
	# byte count as the source, and non-zero) before renaming it into place and
	# sending. A flaky SMB read can leave a truncated file even when cp returns
	# success; without this check Messages would attach a partial/corrupt image.
	# Retry an incomplete copy a few times before giving up — transient share
	# hiccups usually clear on a second attempt.
	local staged="$STAGE_DIR/$base.jpg"
	local staging="$staged.partial"
	local src_size staged_size attempt staged_ok=
	for attempt in 1 2 3; do
		rm -f "$staging"
		if ! cp "$img" "$staging" 2>/dev/null; then
			log "RETRY $base: copy to $staging failed (attempt $attempt/3)"
			continue
		fi
		src_size="$(wc -c <"$img" 2>/dev/null | tr -d ' ')"
		staged_size="$(wc -c <"$staging" 2>/dev/null | tr -d ' ')"
		if [[ -n "$staged_size" && "$staged_size" -ne 0 && "$staged_size" == "$src_size" ]]; then
			staged_ok=1
			break
		fi
		log "RETRY $base: staged copy incomplete (src=${src_size:-?} staged=${staged_size:-?} bytes, attempt $attempt/3)"
	done
	if [[ -z "$staged_ok" ]]; then
		log "FAIL $base: could not stage a complete local copy after 3 attempts"
		rm -f "$staging"
		mv -f "$img" "$phone_file" "$OUTBOX/failed/" 2>/dev/null
		return
	fi
	mv -f "$staging" "$staged"
	log "SEND $base -> $phone (staged $staged, $staged_size bytes)"

	# Kick the caption off in the background now, before the image send, so the
	# (slow) local model runs while Messages is busy delivering the photo instead
	# of after it. The subshell reads the staged local copy and drops its line in
	# a temp file we collect once the image is out. Still fully best-effort.
	# Pick the prompt out here in the main shell — bash 3.2 reseeds $RANDOM
	# per-subshell from the PID, so picking it inside the fork repeats the prompt.
	local cap_file="$staged.caption" cap_pid=
	if [[ "$LLM_ENABLED" == "1" ]]; then
		local prompt="${LLM_PROMPTS[RANDOM % ${#LLM_PROMPTS[@]}]}"
		( generate_comment "$staged" "$base caption" "$prompt"
		  printf '%s' "$GENERATED_COMMENT" > "$cap_file" ) &
		cap_pid=$!
	fi

	# Send the image and the texts as independent steps, each with its own retry
	# loop, so a retry only re-sends whichever piece failed — a guest never gets a
	# duplicate greeting just because the image attach hiccuped. The image goes
	# first, then the greeting and AI caption follow; the sender's trailing delay
	# spaces each send so Messages doesn't drop the next one.
	if ! send_with_retry "$phone" file "$staged" "$base image"; then
		# Reap the background caption job (if any) so we don't orphan its curl,
		# then leave the staged copy in place so it can be inspected after a failure.
		[[ -n "$cap_pid" ]] && wait "$cap_pid" 2>/dev/null
		rm -f "$cap_file"
		mv -f "$img" "$phone_file" "$OUTBOX/failed/" 2>/dev/null
		log "FAIL $base: image send failed after $SEND_ATTEMPTS attempts: $LAST_SEND_ERR (staged copy kept at $staged)"
		return
	fi

	# Collect the caption the background job produced (it ran during the image
	# send). Best-effort: if disabled, unreachable, or it returned nothing, we
	# just send the greeting on its own.
	GENERATED_COMMENT=""
	if [[ -n "$cap_pid" ]]; then
		wait "$cap_pid" 2>/dev/null
		GENERATED_COMMENT="$(cat "$cap_file" 2>/dev/null)"
		rm -f "$cap_file"
	fi
	if [[ -n "$GENERATED_COMMENT" ]]; then
		log "CAPTION $base: $GENERATED_COMMENT"
	fi

	# Join greeting + caption into one message, separated by a blank line when both
	# are present; either may be empty.
	local message=""
	if [[ -n "$GREETING" && -n "$GENERATED_COMMENT" ]]; then
		printf -v message '%s\n\n%s' "$GREETING" "$GENERATED_COMMENT"
	else
		message="${GREETING}${GENERATED_COMMENT}"
	fi

	if [[ -n "$message" ]]; then
		if ! send_with_retry "$phone" text "$message" "$base greeting"; then
			mv -f "$img" "$phone_file" "$OUTBOX/failed/" 2>/dev/null
			log "FAIL $base: greeting send failed after $SEND_ATTEMPTS attempts: $LAST_SEND_ERR (staged copy kept at $staged)"
			return
		fi
	fi

	rm -f "$staged"
	mv -f "$img" "$phone_file" "$OUTBOX/sent/" 2>/dev/null
	log "OK   $base"
}

log "watching $OUTBOX every ${POLL_SECONDS}s (sent/ + failed/ in use). Ctrl-C to stop."
while true; do
	shopt -s nullglob
	for f in "$OUTBOX"/*.phone; do
		process_one "$f"
	done
	shopt -u nullglob
	sleep "$POLL_SECONDS"
done
