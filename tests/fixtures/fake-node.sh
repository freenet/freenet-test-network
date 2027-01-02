#!/bin/sh
# Stands in for a freenet node. It never opens a port. With --fail among its arguments it
# exits at once, as a node does whose WebSocket port is taken; otherwise it keeps running.
for arg in "$@"; do
    if [ "$arg" = --fail ]; then
        echo "fake node starting"
        echo "Error: WebSocket port already in use" >&2
        exit 1
    fi
done
exec sleep 300
