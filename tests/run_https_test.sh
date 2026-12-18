#!/bin/bash
set -e

# Compile the server test
LOG_FILE="$(mktemp)"
BIN_FILE="tests/lang/https_test_bin"
./llm-clang tests/lang/https_test.llm -o "$BIN_FILE"

# Start the server
if command -v valgrind >/dev/null 2>&1; then
    echo "Running HTTPS Server test under Valgrind..."
    valgrind --leak-check=full --error-exitcode=99 "$BIN_FILE" > "$LOG_FILE" 2>&1 &
    SERVER_PID=$!
    sleep 2
else
    echo "Starting HTTPS Server..."
    "$BIN_FILE" > "$LOG_FILE" 2>&1 &
    SERVER_PID=$!
    sleep 0.5
fi

cleanup() {
    kill $SERVER_PID >/dev/null 2>&1 || true
    rm -f "$BIN_FILE" "$LOG_FILE"
}
trap cleanup EXIT

curl_retry() {
    local i=0 out="" rc=0
    while [ $i -lt 60 ]; do
        rc=0; out=$(curl "$@") || rc=$?
        if [ $rc -eq 0 ]; then printf '%s' "$out"; return 0; fi
        [ $rc -ne 7 ] && return $rc
        sleep 0.1; i=$((i + 1))
    done
    curl "$@"
}

# Send first request (retry ECONNREFUSED while valgrind initializes TLS)
echo "Sending first request..."
RES1=$(curl_retry -k -s https://127.0.0.1:8443/first_path)
echo "Response 1: $RES1"

# Send second request
echo "Sending second request..."
RES2=$(curl -k -s https://127.0.0.1:8443/second_path)
echo "Response 2: $RES2"

# Wait for server to exit
wait $SERVER_PID
EXIT_CODE=$?

# Check logs
echo "Server output logs:"
cat "$LOG_FILE"

# Verify exit code
if [ $EXIT_CODE -ne 0 ] && [ $EXIT_CODE -ne 99 ]; then
    echo "FAIL: Server exited with non-zero code $EXIT_CODE"
    exit 1
fi

if [ $EXIT_CODE -eq 99 ]; then
    echo "FAIL: Valgrind detected memory leaks/errors"
    exit 1
fi

# Verify responses
if [ "$RES1" != "Hello from llmlang HTTPS server" ]; then
    echo "FAIL: Response 1 mismatch"
    exit 1
fi

if [ "$RES2" != '{"status":"ok"}' ]; then
    echo "FAIL: Response 2 mismatch"
    exit 1
fi

if ! grep -q "Received HTTPS request for: /first_path" "$LOG_FILE"; then
    echo "FAIL: Log did not contain first path"
    exit 1
fi

if ! grep -q "Received HTTPS request for: /second_path" "$LOG_FILE"; then
    echo "FAIL: Log did not contain second path"
    exit 1
fi

echo "PASS: HTTPS Server integration test succeeded!"
