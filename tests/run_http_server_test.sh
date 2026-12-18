#!/bin/bash
set -e

# Compile the server test
LOG_FILE="$(mktemp)"
BIN_FILE="tests/lang/http_server_test_bin"
./llm-clang tests/lang/http_server_test.llm -o "$BIN_FILE"

# Start the server
if command -v valgrind >/dev/null 2>&1; then
    echo "Running HTTP Server test under Valgrind..."
    valgrind --leak-check=full --error-exitcode=99 "$BIN_FILE" > "$LOG_FILE" 2>&1 &
    SERVER_PID=$!
else
    echo "Starting HTTP Server..."
    "$BIN_FILE" > "$LOG_FILE" 2>&1 &
    SERVER_PID=$!
fi

cleanup() {
    kill $SERVER_PID >/dev/null 2>&1 || true
    rm -f "$BIN_FILE" "$LOG_FILE"
}
trap cleanup EXIT

# Wait until the server has bound port 8081 (up to 10s under heavy valgrind load).
for _ in $(seq 1 100); do
    if grep -q "Server started on 8081" "$LOG_FILE" 2>/dev/null; then
        break
    fi
    kill -0 "$SERVER_PID" 2>/dev/null || break
    sleep 0.1
done

curl_retry() {
    local i=0 out="" rc=0
    while [ $i -lt 50 ]; do
        rc=0; out=$(curl "$@") || rc=$?
        if [ $rc -eq 0 ]; then printf '%s' "$out"; return 0; fi
        [ $rc -ne 7 ] && return $rc
        sleep 0.1; i=$((i + 1))
    done
    curl "$@"
}

# Send first request
echo "Sending first request..."
RES1=$(curl_retry -s http://127.0.0.1:8081/first_path)
echo "Response 1: $RES1"

# Send second request
echo "Sending second request..."
RES2=$(curl -s http://127.0.0.1:8081/second_path)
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
if [ "$RES1" != "Hello from llmlang server" ]; then
    echo "FAIL: Response 1 mismatch"
    exit 1
fi

if [ "$RES2" != '{"status":"ok"}' ]; then
    echo "FAIL: Response 2 mismatch"
    exit 1
fi

if ! grep -q "Received request for: /first_path" "$LOG_FILE"; then
    echo "FAIL: Log did not contain first path"
    exit 1
fi

if ! grep -q "Received request for: /second_path" "$LOG_FILE"; then
    echo "FAIL: Log did not contain second path"
    exit 1
fi

echo "PASS: HTTP Server integration test succeeded!"
