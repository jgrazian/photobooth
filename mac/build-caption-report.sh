#!/usr/bin/env bash
#
# Build a "<phone>\n<caption>\n\n" report by matching the AI captions printed in
# the watcher log to the per-job .phone sidecar files.
#
# For each job the watcher logs a line:
#   <ts>  CAPTION <base>: <caption text...>
# A caption may span several lines (e.g. haiku): the first line carries the
# "CAPTION <base>:" marker and any following NON-timestamped lines are
# continuation text, up to the next timestamped log line.
#
# The destination number for <base> is read from <DIR>/<base>.phone (the sidecar
# the booth wrote), falling back to the number in the log's "SEND ... -> <phone>"
# line if that file is missing.
#
# Usage: build-caption-report.sh [LOG] [DIR] [OUT]
#   LOG  watcher log            (default: ~/Documents/watcher.log)
#   DIR  folder with .phone files (default: ~/Pictures/wedding)
#   OUT  output report file     (default: ~/Documents/caption-report.txt)

set -uo pipefail

LOG="${1:-$HOME/Documents/watcher.log}"
DIR="${2:-$HOME/Pictures/wedding}"
OUT="${3:-$HOME/Documents/caption-report.txt}"

if [[ ! -f "$LOG" ]]; then
	echo "ERROR: log not found: $LOG" >&2
	exit 1
fi
if [[ ! -d "$DIR" ]]; then
	echo "ERROR: phone-file dir not found: $DIR" >&2
	exit 1
fi

awk -v dir="$DIR" '
# Emit the caption we have been accumulating, looking up its phone number.
function flush(   phonefile, line, phone) {
	if (base == "") return
	phone = ""
	phonefile = dir "/" base ".phone"
	if ((getline line < phonefile) > 0) phone = line
	close(phonefile)
	gsub(/[ \t\r\n]/, "", phone)
	if (phone == "") phone = logphone[base]   # fall back to the SEND line
	if (phone == "") { phone = "UNKNOWN"; missing++ }
	sub(/[ \t\r\n]+$/, "", cap)               # trim trailing blank lines
	printf "%s\n%s\n\n", phone, cap
	count++
	base = ""; cap = ""
}

# A timestamped line ends any caption in progress and may start a new one.
/^[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9] [0-9][0-9]:[0-9][0-9]:[0-9][0-9]  / {
	flush()
	rest = $0
	sub(/^[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9] [0-9][0-9]:[0-9][0-9]:[0-9][0-9]  /, "", rest)

	if (rest ~ /^SEND /) {
		# SEND <base> -> <phone> (staged ...)
		n = split(rest, a, " ")
		if (n >= 4 && a[3] == "->") logphone[a[2]] = a[4]
	} else if (rest ~ /^CAPTION /) {
		# CAPTION <base>: <text>
		r2 = substr(rest, 9)              # drop "CAPTION "
		idx = index(r2, ": ")
		if (idx > 0) {
			base = substr(r2, 1, idx - 1)
			cap = substr(r2, idx + 2)
		}
	}
	next
}

# Non-timestamped line: continuation of the current caption (preserve blanks).
{ if (base != "") cap = cap "\n" $0 }

END {
	flush()
	printf "matched %d caption(s)%s\n", count, \
		(missing ? " (" missing " with no phone found)" : "") > "/dev/stderr"
}
' "$LOG" > "$OUT"

echo "Wrote $OUT"
