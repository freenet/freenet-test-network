#!/bin/bash
# trace-tx.sh - Trace a transaction ID across all peer logs
#
# Usage:
#   trace-tx.sh <tx_id> <log_dir>
#   trace-tx.sh <tx_id>  # Uses running Docker containers
#
# Shows the message flow as a transaction traverses the network

set -euo pipefail

if [[ $# -lt 1 ]]; then
    echo "Usage: $0 <tx_id> [log_dir]"
    echo ""
    echo "Examples:"
    echo "  $0 01KB1CERB6N7KT9XD0F0JR6F80 /tmp/freenet-test-networks/20251127-001234"
    echo "  $0 01KB1CERB6N7KT9XD0F0JR6F80  # Uses running Docker containers"
    exit 1
fi

TX_ID="$1"
LOG_DIR="${2:-}"

echo "=== Tracing transaction: $TX_ID ==="
echo ""

# shellcheck source=scripts/log-lib.sh
source "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")/log-lib.sh"

tmpfile=$(mktemp)
trap 'rm -f "$tmpfile"' EXIT

# Label one peer's log (stdin) and keep the lines that mention the transaction.
# Finding none is normal: a transaction need not reach every peer.
matching_lines() {
    label_lines "$1" | { grep -aF -- "$TX_ID" || [[ $? -eq 1 ]]; }
}

if [[ -n "$LOG_DIR" ]]; then
    # Read from log directory
    if [[ ! -d "$LOG_DIR" ]]; then
        echo "Error: $LOG_DIR is not a directory" >&2
        exit 1
    fi
    for log_file in "$LOG_DIR"/*/peer.log; do
        [[ -f "$log_file" ]] || continue
        peer_name=$(basename "$(dirname "$log_file")")
        matching_lines "$peer_name" < "$log_file" >> "$tmpfile" ||
            echo "Warning: could not read $log_file" >&2
    done
else
    # Read from running Docker containers
    if ! containers=$(docker ps --filter "name=freenet-nat" --format "{{.Names}}"); then
        echo "Error: could not list Docker containers; pass a log directory to read files instead" >&2
        exit 1
    fi
    for container in $containers; do
        peer_name=$(echo "$container" | sed 's/.*-\(gw-[0-9]*\|peer-[0-9]*\)$/\1/' | sed 's/-//')
        docker logs "$container" 2>&1 | matching_lines "$peer_name" >> "$tmpfile" ||
            echo "Warning: could not read the logs of $container" >&2
    done
fi

# Sort by timestamp and display
if [[ -s "$tmpfile" ]]; then
    sort_by_time "$tmpfile" | while IFS= read -r line; do
        # Color code by message type
        if [[ "$line" =~ FindOptimalPeer|CheckConnectivity ]]; then
            printf '\033[33m%s\033[0m\n' "$line"  # Yellow for requests
        elif [[ "$line" =~ AcceptedBy|Connected ]]; then
            printf '\033[32m%s\033[0m\n' "$line"  # Green for success
        elif [[ "$line" =~ ERROR|Failed|rejected ]]; then
            printf '\033[31m%s\033[0m\n' "$line"  # Red for errors
        else
            printf '%s\n' "$line"
        fi
    done

    echo ""
    echo "=== Summary ==="
    echo "Total messages: $(wc -l < "$tmpfile" | tr -d ' ')"
    echo "Peers involved: $(cut -d']' -f1 "$tmpfile" | tr -d '[' | sort -u | paste -sd' ' -)"
else
    echo "No messages found for transaction $TX_ID"
fi
