"""Discovery fixture: two usable models and an advertised but unavailable model."""
import json
import sys
model = "first"
for line in sys.stdin:
    msg = json.loads(line)
    if "id" not in msg:
        continue
    requested = msg.get("params", {}).get("value")
    if requested == "unavailable":
        result = {"error": {"code": -32602, "message": "model not available"}}
    else:
        model = requested or model
        level = "high" if model == "second" else "medium"
        options = [{"id": "effort", "type": "select", "category": "thought_level",
            "currentValue": level, "options": [{"value": "medium"}, {"value": "high"}]}]
        if model == "second":
            options.append({"id": "fast-mode", "type": "boolean", "currentValue": False})
        result = {"result": {"configOptions": options}}
    print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], **result}), flush=True)
