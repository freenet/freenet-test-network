# log-lib.sh - Helpers shared by the log scripts. Source this file, do not run it.
# shellcheck shell=bash

# Read one peer's log on stdin and print each line as "[peer] <timestamp> ...",
# without ANSI colour codes or the indent that Freenet's log format puts before
# the timestamp. A line with no timestamp of its own (panic text, backtraces,
# multi-line messages) gets the one before it, so that sort_by_time keeps it in
# place.
label_lines() {
    PEER="$1" LC_ALL=C awk '
        BEGIN { ts = "0000-00-00T00:00:00Z" }
        {
            gsub(/\033\[[0-9;]*m/, "")
            if ($0 ~ /^[ \t]*[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]T[0-9][0-9]:[0-9][0-9]:[0-9][0-9]/) {
                sub(/^[ \t]+/, "")
                ts = $1
                print "[" ENVIRON["PEER"] "] " $0
            } else {
                print "[" ENVIRON["PEER"] "] " ts " " $0
            }
        }'
}

# Merge labelled lines into time order. Timestamps are UTC, so text order is time
# order. The sort is stable, so lines with equal timestamps keep their order.
sort_by_time() {
    LC_ALL=C sort -s -k2,2 "$@"
}
