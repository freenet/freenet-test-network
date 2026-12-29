#!/bin/bash
# aggregate-logs.sh - Aggregate and merge logs from multiple Freenet peers
#
# Usage:
#   aggregate-logs.sh <log_dir>              # Aggregate all peer logs
#   aggregate-logs.sh <log_dir> --grep <pattern>  # Filter by pattern
#   aggregate-logs.sh <log_dir> --trace <tx_id>   # Trace a transaction
#
# Output: Merged logs sorted by timestamp with peer ID prefix. A line without a
# timestamp (panic text, backtraces) is shown under the timestamp before it.

set -euo pipefail

# shellcheck source=scripts/log-lib.sh
source "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")/log-lib.sh"

usage() {
    echo "Usage: $0 <log_dir> [options]"
    echo ""
    echo "Options:"
    echo "  --grep <pattern>    Filter logs matching pattern"
    echo "  --trace <tx_id>     Trace a specific transaction across peers"
    echo "  --level <level>     Filter by log level (INFO, WARN, ERROR, DEBUG)"
    echo "                      Hides lines that have no level, such as panics and backtraces"
    echo "  --peer <peer_id>    Show logs only from specific peer"
    echo "  --last <n>          Show only last n lines"
    echo "  --connections       Show only connection-related messages"
    echo "  --help              Show this help"
    exit 1
}

LOG_DIR=""
GREP_PATTERN=""
TRACE_TX=""
LEVEL_FILTER=""
PEER_FILTER=""
LAST_N=""
CONNECTIONS_ONLY=false

# Parse arguments
while [[ $# -gt 0 ]]; do
    case $1 in
        --grep)
            GREP_PATTERN="$2"
            shift 2
            ;;
        --trace)
            TRACE_TX="$2"
            shift 2
            ;;
        --level)
            LEVEL_FILTER="$2"
            shift 2
            ;;
        --peer)
            PEER_FILTER="$2"
            shift 2
            ;;
        --last)
            LAST_N="$2"
            shift 2
            ;;
        --connections)
            CONNECTIONS_ONLY=true
            shift
            ;;
        --help|-h)
            usage
            ;;
        -*)
            echo "Unknown option: $1"
            usage
            ;;
        *)
            if [[ -z "$LOG_DIR" ]]; then
                LOG_DIR="$1"
            else
                echo "Unexpected argument: $1"
                usage
            fi
            shift
            ;;
    esac
done

if [[ -z "$LOG_DIR" ]]; then
    echo "Error: log directory required"
    usage
fi

if [[ ! -d "$LOG_DIR" ]]; then
    echo "Error: $LOG_DIR is not a directory"
    exit 1
fi

# All temp files go here, so that one trap removes them
workdir=$(mktemp -d)
trap 'rm -rf "$workdir"' EXIT

# Collect and prefix logs from all peers
collect_logs() {
    local tmpfile="$workdir/collected"
    : > "$tmpfile"

    # Process each peer directory
    for peer_dir in "$LOG_DIR"/*/; do
        if [[ -d "$peer_dir" ]]; then
            peer_name=$(basename "$peer_dir")
            log_file="$peer_dir/peer.log"

            # Skip if no log file
            if [[ ! -f "$log_file" ]]; then
                # Try Docker log collection for running containers
                if docker ps --filter "name=freenet-nat.*${peer_name}" --format "{{.Names}}" 2>/dev/null | grep -q .; then
                    container=$(docker ps --filter "name=freenet-nat.*${peer_name}" --format "{{.Names}}" | head -1)
                    if [[ -n "$container" ]]; then
                        docker logs "$container" 2>&1 | label_lines "$peer_name" >> "$tmpfile" ||
                            echo "Warning: could not read the logs of $container" >&2
                    fi
                fi
                continue
            fi

            # Read log file and prefix with peer name
            label_lines "$peer_name" < "$log_file" >> "$tmpfile" ||
                echo "Warning: could not read $log_file" >&2
        fi
    done

    echo "$tmpfile"
}

# Main processing
tmpfile=$(collect_logs)

# Apply filters
result="$tmpfile"

if [[ -n "$PEER_FILTER" ]]; then
    filtered=$(mktemp "$workdir/XXXXXX")
    grep -a "^\[$PEER_FILTER\]" "$result" > "$filtered" || true
    result="$filtered"
fi

if [[ -n "$LEVEL_FILTER" ]]; then
    filtered=$(mktemp "$workdir/XXXXXX")
    grep -a -i " $LEVEL_FILTER " "$result" > "$filtered" || true
    result="$filtered"
fi

if [[ -n "$GREP_PATTERN" ]]; then
    filtered=$(mktemp "$workdir/XXXXXX")
    grep -a -E -e "$GREP_PATTERN" "$result" > "$filtered" || true
    result="$filtered"
fi

if [[ -n "$TRACE_TX" ]]; then
    filtered=$(mktemp "$workdir/XXXXXX")
    grep -aF -e "$TRACE_TX" "$result" > "$filtered" || true
    result="$filtered"
fi

if [[ "$CONNECTIONS_ONLY" == "true" ]]; then
    filtered=$(mktemp "$workdir/XXXXXX")
    grep -a -E "(connection|connect|Connected|disconnect|Disconnected|peer.*joined|peer.*left|current_connections)" "$result" > "$filtered" || true
    result="$filtered"
fi

# Sort by timestamp (field after [peer_name])
sorted="$workdir/sorted"
sort_by_time "$result" > "$sorted"

# Apply --last filter
if [[ -n "$LAST_N" ]]; then
    tail -n "$LAST_N" "$sorted"
else
    cat "$sorted"
fi
