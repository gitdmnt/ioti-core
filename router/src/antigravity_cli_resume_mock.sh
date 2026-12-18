# A stand-in for `agy acp` for the resume and replay tests of antigravity_cli_tests.rs. It logs every request
# to requests.log beside its --gemini-dir, numbers the sessions it makes across launches (s-1, s-2, ...), keeps
# a conversation file for each, resumes only a session whose file is there (-32603 otherwise, as agy 1.6.0),
# and answers a prompt with "answer", or as a summarizing session would.
set -e
root=${3//\\//}
log="$root/../requests.log"
counter="$root/../sessions"
id_re='"id":([0-9]+)'
method_re='"method":"([a-z_/]+)"'
sid_re='"sessionId":"([^"]+)"'
config='[{"id":"model","type":"select","currentValue":"gemini-4-neon","options":[{"value":"gemini-4-carbon","name":"Carbon"},{"value":"gemini-4-neon","name":"Neon"}]}]'
rpc() {
  printf '%s\n' "{\"jsonrpc\":\"2.0\",\"id\":$1,\"result\":$2}"
}
say() {
  printf '%s\n' "{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"sessionId\":\"$1\",\"update\":{\"sessionUpdate\":\"agent_message_chunk\",\"content\":{\"type\":\"text\",\"text\":\"$2\"}}}}"
}
while IFS= read -r line; do
  printf '%s\n' "$line" >>"$log"
  [[ $line =~ $method_re ]] || continue
  method=${BASH_REMATCH[1]}
  [[ $line =~ $id_re ]] || continue
  id=${BASH_REMATCH[1]}
  case $method in
    initialize)
      rpc "$id" '{"protocolVersion":1}'
      ;;
    session/new)
      n=$(($(cat "$counter" 2>/dev/null || echo 0) + 1))
      echo "$n" >"$counter"
      sid="s-$n"
      mkdir -p "$root/antigravity-cli/conversations"
      : >"$root/antigravity-cli/conversations/$sid.db"
      rpc "$id" "{\"sessionId\":\"$sid\",\"configOptions\":$config}"
      ;;
    session/resume)
      [[ $line =~ $sid_re ]]
      if [[ -e $root/antigravity-cli/conversations/${BASH_REMATCH[1]}.db ]]; then
        rpc "$id" "{\"configOptions\":$config}"
      else
        printf '%s\n' "{\"jsonrpc\":\"2.0\",\"id\":$id,\"error\":{\"code\":-32603,\"message\":\"Internal error\"}}"
      fi
      ;;
    session/set_config_option)
      rpc "$id" "{\"configOptions\":$config}"
      ;;
    session/prompt)
      [[ $line =~ $sid_re ]]
      sid=${BASH_REMATCH[1]}
      if [[ $line == *'Reply with the summary only'* ]]; then
        say "$sid" "SUMMARY-TEXT"
      elif [[ $line == *'Reply only with OK'* ]]; then
        say "$sid" "OK"
      else
        say "$sid" "answer"
      fi
      rpc "$id" '{"stopReason":"end_turn","usage":{"inputTokens":1}}'
      ;;
  esac
done
