# A stand-in for `agy acp`, for antigravity_cli_tests.rs (which puts it in a script by
# `ioti_platform::process::script` and edits lines of it for some tests). Any check that fails ends it, and the
# host then sees its pipe close.
set -e
id_re='"id":([0-9]+)'
quote='"'

[[ $1 == acp && $2 == --gemini-dir && $4 == --ide-mcp-port && " $* " != *" --agent "* ]]
root=${3//\\//}
[[ ! -e $root/config/agents ]]
hooks=$(<"$root/config/hooks.json")
# The matcher is written for Go RE2; without its flag and its non-capturing group it is a POSIX one.
matcher_re='"matcher":"([^"]*)"'
[[ $hooks =~ $matcher_re ]]
re2='(?s)^(?:'
[[ ${BASH_REMATCH[1]} == "$re2"* ]]
matcher="^(${BASH_REMATCH[1]#"$re2"}"
for name in run_command read_file mcp mcp_other_lookup mcp_ide-tools list_resources $'x\ny'; do
  [[ $name =~ $matcher ]]
done
for name in mcp_ide-tools_lookup mcp_ide-tools_; do
  [[ ! $name =~ $matcher ]]
done
command_re='"command":"(([^"\\]|\\.)*)"'
[[ $hooks =~ $command_re ]]
gate=${BASH_REMATCH[1]//\\$quote/$quote}
[[ $(eval "$gate") == *'"decision":"deny"'* ]]
[[ . -ef $root/workspace && -z $(ls -A) ]]
[[ $SSH_TTY == ioti-agy-file-auth && $AGY_CLI_FORCE_FILE_TOKEN_STORAGE == 1 ]]
[[ $(<"$root/antigravity-cli/antigravity-oauth-token") == *'"access_token":"fake-access"'* ]]
exec 3<>"/dev/tcp/127.0.0.1/$5"

# One frame, deliberately split across simultaneous ACP and MCP traffic.
emit() {
  printf '%s' "${1:0:5}"
  sleep 0.002
  printf '%s\n' "${1:5}"
}
rpc() {
  emit "{\"jsonrpc\":\"2.0\",\"id\":$1,\"result\":$2}"
}
update() {
  emit "{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"sessionId\":\"mock-session\",\"update\":$1}}"
}
# Sends a request to the host's MCP server and reads its answer into `reply`.
mcp() {
  printf '%s\n' "$1" >&3
  IFS= read -r reply <&3
}
config='{"configOptions":[{"id":"model","type":"select","currentValue":"gemini-4-carbon-medium","options":[{"value":"gemini-4-carbon-medium","name":"medium"}]}]}'
method_re='"method":"([a-z_/]+)"'
cwd_re='"cwd":"([^"]*)"'
# A prompt of one part with this text.
use_tool_re='"prompt":\[\{[^{}]*"text":"use tool"[^{}]*\}\]'
next_user_re='"prompt":\[\{[^{}]*"text":"next user"[^{}]*\}\]'

while IFS= read -r line; do
  [[ $line =~ $method_re ]] || continue
  method=${BASH_REMATCH[1]}
  [[ $line =~ $id_re ]] || continue
  id=${BASH_REMATCH[1]}
  case $method in
    initialize)
      rpc "$id" '{"protocolVersion":1,"agentCapabilities":{}}'
      ;;
    session/new)
      [[ $line == *'"append":"system\n\n'*'mcp_ide-tools_'* ]]
      [[ $line =~ $cwd_re ]]
      cwd=${BASH_REMATCH[1]//\\\\//}
      [[ $cwd -ef $root/workspace ]]
      rpc "$id" "{\"sessionId\":\"mock-session\",${config:1}"
      ;;
    session/set_config_option)
      if [[ $line == *'"configId":"model"'* ]]; then
        [[ $line == *'"value":"gemini-4-carbon-medium"'* ]]
      fi
      rpc "$id" "$config"
      ;;
    session/prompt)
      if [[ $line =~ $use_tool_re ]]; then
        mcp '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}'
        [[ $reply == *'"capabilities":{"tools":{}}'* ]]
        mcp '{"jsonrpc":"2.0","id":2,"method":"tools/list"}'
        [[ $reply == *'"tools":[{'*'"name":"lookup"'* ]]
        update '{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"thinking"}}'
        update '{"sessionUpdate":"tool_call","title":"touch x","name":"run_command","toolCallId":"builtin-id","status":"in_progress","kind":"execute"}'
        update '{"sessionUpdate":"tool_call_update","title":"touch x","name":"run_command","toolCallId":"builtin-id","status":"failed","kind":"execute"}'
        update '{"sessionUpdate":"tool_call","title":"mcp_ide-tools_lookup","toolCallId":"native-id","status":"pending","kind":"other"}'
        printf '%s\n' '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"lookup","arguments":{"query":"abc"},"_meta":{"antigravity.google/conversation_id":"mock-session"}}}' >&3
        IFS= read -r result <&3
        [[ $result == *'"id":3'* && $result == *'"text":"tool answer"'* ]]
        update '{"sessionUpdate":"tool_call_update","title":"Run mcp_ide-tools_lookup","name":"mcp_ide-tools_lookup","toolCallId":"native-id","status":"completed","kind":"other"}'
        update '{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"continued"}}'
        rpc "$id" '{"stopReason":"end_turn","usage":{"inputTokens":3,"outputTokens":4}}'
      elif [[ $line =~ $next_user_re ]]; then
        update '{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"next answer"}}'
        rpc "$id" '{"stopReason":"end_turn"}'
      else
        update '{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"replayed"}}'
        rpc "$id" '{"stopReason":"end_turn"}'
      fi
      ;;
  esac
done
