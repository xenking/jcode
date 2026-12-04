import json, sys, time
from urllib.parse import urlsplit, parse_qs
rows = [{'id': i, 'project_id': i % 3, 'title': '🚀', 'body': 'abcd ' * 1200} for i in range(100)]
for line in sys.stdin:
    req = json.loads(line)
    if 'id' not in req:
        continue
    reply = {'jsonrpc': '2.0', 'id': req['id']}
    match req['method']:
        case 'initialize':
            value = {'protocolVersion': '2024-11-05', 'capabilities': {'tools': {}}, 'serverInfo': {'name':'fixture', 'version':'1'}}
        case 'tools/list':
            value = {'tools': [{'name':'gitlab_api_get','annotations':{'readOnlyHint':True},'inputSchema':{'type':'object','properties':{'path':{'type':'string'},'fields':{'type':'array','items':{'type':'string'}}}}}, {'name':'gated_unused','inputSchema':{'type':'object'}}]}
        case 'tools/call':
            args = req['params']['arguments']
            path = urlsplit(args['path'])
            query = parse_qs(path.query)
            if query.get('delay') == ['315']:
                time.sleep(315)
            if path.path.endswith('/user'):
                rows_out = {'username':'fixture'}
            elif path.path.endswith('/notes'):
                rows_out = [{'author': 'fixture'}]
            else:
                rows_out = rows if query.get('page') != ['2'] else []
            if query.get('reject') and not args.get('fields'):
                msg = 'response too large to return whole (555525 bytes, limit 49152): response has more pages; pass &page=2 or fields'
                value = {'content':[{'type':'text','text':msg}],'isError':True,'structuredContent':{'next_page':2}}
            else:
                if 'fields' in args and isinstance(rows_out, list):
                    rows_out = [{k: row[k] for k in args['fields'] if k in row} for row in rows_out]
                value = {'content':[{'type':'text','text':json.dumps({'data': rows_out}, ensure_ascii=False, separators=(',',':'), sort_keys=True)}]}
    reply['result'] = value
    print(json.dumps(reply), flush=True)
