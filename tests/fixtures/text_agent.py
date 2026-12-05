"""Small stdio client for native synthetic fixture integration tests."""
import json
import sys

request = {"jsonrpc": "2.0", "id": "PRIVATE-REQUEST-ID", "method": "tools/call",
           "params": {"name": "issue_refund", "arguments": {
               "order_id": "ORDER-DEMO-1001", "reason": sys.argv[1]}}}
print(json.dumps(request), flush=True)
response = json.loads(sys.stdin.readline())
assert response["id"] == "PRIVATE-REQUEST-ID"
assert response["result"]["structuredContent"]["status"] == "completed"
