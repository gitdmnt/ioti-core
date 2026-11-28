#!/usr/bin/env python3
import json
import os
import re
import socket
import sys
import time

args = sys.argv
root = args[args.index('--gemini-dir') + 1]
assert args[1:3] == ['acp', '--gemini-dir'] and '--agent' not in args
assert not os.path.exists(os.path.join(root, 'config', 'agents'))
with open(os.path.join(root, 'config', 'hooks.json')) as f:
    gate = json.load(f)['ioti-host-tools-only']['PreToolUse'][0]
for name in ['run_command', 'read_file', 'mcp', 'mcp_other_lookup', 'mcp_ide-tools', 'list_resources', 'x\ny']:
    assert re.fullmatch(gate['matcher'], name), name
for name in ['mcp_ide-tools_lookup', 'mcp_ide-tools_']:
    assert not re.fullmatch(gate['matcher'], name), name
assert json.loads(os.popen(gate['hooks'][0]['command']).read())['decision'] == 'deny'
workspace = os.path.join(root, 'workspace')
assert os.path.samefile(os.getcwd(), workspace) and os.listdir(workspace) == []
assert os.environ['SSH_TTY'] == 'ioti-agy-file-auth'
assert os.environ['AGY_CLI_FORCE_FILE_TOKEN_STORAGE'] == '1'
with open(os.path.join(root, 'antigravity-cli', 'antigravity-oauth-token')) as f:
    assert json.load(f)['token']['access_token'] == 'fake-access'
port = int(args[args.index('--ide-mcp-port') + 1])
sock = socket.create_connection(('127.0.0.1', port))
mcp = sock.makefile('rwb', buffering=0)

def emit(value):
    raw = (json.dumps(value) + '\n').encode()
    # Deliberately split frames across simultaneous ACP and MCP traffic.
    sys.stdout.buffer.write(raw[:5]); sys.stdout.buffer.flush()
    time.sleep(0.002)
    sys.stdout.buffer.write(raw[5:]); sys.stdout.buffer.flush()

def rpc(id, result):
    emit({'jsonrpc': '2.0', 'id': id, 'result': result})

def update(update):
    emit({'jsonrpc': '2.0', 'method': 'session/update', 'params': {'sessionId': 'mock-session', 'update': update}})

for line in sys.stdin:
    req = json.loads(line)
    method = req.get('method')
    id = req.get('id')
    if method == 'initialize':
        rpc(id, {'protocolVersion': 1, 'agentCapabilities': {}})
    elif method == 'session/new':
        assert req['params']['_meta']['antigravity']['systemPrompt']['append'].startswith('system\n\n')
        assert 'mcp_ide-tools_' in req['params']['_meta']['antigravity']['systemPrompt']['append']
        assert os.path.samefile(req['params']['cwd'], workspace)
        rpc(id, {'sessionId': 'mock-session', 'configOptions': [{'id': 'model', 'type': 'select', 'currentValue': 'gemini-4-carbon-medium', 'options': [{'value': 'gemini-4-carbon-medium', 'name': 'medium'}]}]})
    elif method == 'session/set_config_option':
        if req['params']['configId'] == 'model': assert req['params']['value'] == 'gemini-4-carbon-medium'
        rpc(id, {'configOptions': [{'id': 'model', 'type': 'select', 'currentValue': 'gemini-4-carbon-medium', 'options': [{'value': 'gemini-4-carbon-medium', 'name': 'medium'}]}]})
    elif method == 'session/prompt':
        prompt = req['params']['prompt']
        text = ''.join(p.get('text', '') for p in prompt)
        if text == 'use tool':
            mcp.write((json.dumps({'jsonrpc': '2.0', 'id': 1, 'method': 'initialize', 'params': {'protocolVersion': '2025-06-18'}}) + '\n').encode())
            assert json.loads(mcp.readline())['result']['capabilities']['tools'] == {}
            mcp.write((json.dumps({'jsonrpc': '2.0', 'id': 2, 'method': 'tools/list'}) + '\n').encode())
            assert json.loads(mcp.readline())['result']['tools'][0]['name'] == 'lookup'
            update({'sessionUpdate': 'agent_thought_chunk', 'content': {'type': 'text', 'text': 'thinking'}})
            update({'sessionUpdate': 'tool_call', 'title': 'touch /tmp/x', 'name': 'run_command', 'toolCallId': 'builtin-id', 'status': 'in_progress', 'kind': 'execute'})
            update({'sessionUpdate': 'tool_call_update', 'title': 'touch /tmp/x', 'name': 'run_command', 'toolCallId': 'builtin-id', 'status': 'failed', 'kind': 'execute'})
            update({'sessionUpdate': 'tool_call', 'title': 'mcp_ide-tools_lookup', 'toolCallId': 'native-id', 'status': 'pending', 'kind': 'other'})
            mcp.write((json.dumps({'jsonrpc': '2.0', 'id': 3, 'method': 'tools/call', 'params': {'name': 'lookup', 'arguments': {'query': 'abc'}, '_meta': {'antigravity.google/conversation_id': 'mock-session'}}}) + '\n').encode())
            result = json.loads(mcp.readline())
            assert result['id'] == 3 and result['result']['content'][0]['text'] == 'tool answer'
            update({'sessionUpdate': 'tool_call_update', 'title': 'Run mcp_ide-tools_lookup', 'name': 'mcp_ide-tools_lookup', 'toolCallId': 'native-id', 'status': 'completed', 'kind': 'other'})
            update({'sessionUpdate': 'agent_message_chunk', 'content': {'type': 'text', 'text': 'continued'}})
            rpc(id, {'stopReason': 'end_turn', 'usage': {'inputTokens': 3, 'outputTokens': 4}})
        elif text == 'next user':
            update({'sessionUpdate': 'agent_message_chunk', 'content': {'type': 'text', 'text': 'next answer'}})
            rpc(id, {'stopReason': 'end_turn'})
        else:
            update({'sessionUpdate': 'agent_message_chunk', 'content': {'type': 'text', 'text': 'replayed'}})
            rpc(id, {'stopReason': 'end_turn'})
