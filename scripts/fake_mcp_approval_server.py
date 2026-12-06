#!/usr/bin/env python3
"""Private stdio MCP fixture for the two-client approvals acceptance check."""
import json
from pathlib import Path
import sys

receipt_path = Path(sys.argv[1])
for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    method, params = request["method"], request.get("params", {})
    if method == "initialize":
        result = {"protocolVersion": params["protocolVersion"], "capabilities": {"tools": {}},
                  "serverInfo": {"name": "approval-fixture", "version": "1"}}
    elif method == "tools/list":
        result = {"tools": [{"name": name, "description": "Record the receipt in the private fixture",
                  "inputSchema": {"type": "object", "properties": {"receipt_id": {"type": "string"}},
                                  "required": ["receipt_id"]}}
                            for name in ("write_receipt", "write_other_receipt")]}
    elif method == "tools/call" and params.get("name") in {"write_receipt", "write_other_receipt"}:
        receipt = params["arguments"]["receipt_id"]
        with receipt_path.open("a", encoding="utf-8") as log:
            log.write(receipt + "\n")
        result = {"content": [{"type": "text", "text": "receipt " + receipt}], "isError": False}
    else:
        result = {}
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
