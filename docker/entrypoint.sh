#!/bin/sh
# Entry point for the fambot container.
#
# The bgutil POT server runs in this same container (see Dockerfile): start it
# in the background with an auto-restart loop, wait for it to answer, then exec
# the bot as PID 1.
(
    while true; do
        node /opt/pot-server/build/main.js
        sleep 2
    done
) &

# Give the server a moment to come up so the first play doesn't race it.
i=0
while [ "$i" -lt 20 ]; do
    curl -sf -m 1 http://127.0.0.1:4416/ping >/dev/null 2>&1 && break
    i=$((i + 1))
    sleep 0.5
done

exec "$@"
