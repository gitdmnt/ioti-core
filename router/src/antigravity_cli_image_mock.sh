# A stand-in for `agy acp` in an image session, for antigravity_cli_tests.rs. Any check that fails ends it,
# and the host then sees its pipe close.
set -e
id_re='"id":([0-9]+)'
method_re='"method":"([a-z_/]+)"'

[[ $1 == acp && $2 == --agent && $3 == ioti-image && $4 == --gemini-dir && $6 == --dangerously-skip-permissions && $# == 6 ]]
root=${5//\\//}
agent=$(<"$root/config/agents/ioti-image.md")
[[ $agent == *$'\nname: ioti-image\n'* && $agent == *$'\ntools: [generate_image]\n'* ]]
hooks=$(<"$root/config/hooks.json")
# The matcher is written for Go RE2; without its flag and its non-capturing group it is a POSIX one.
matcher_re='"matcher":"([^"]*)"'
[[ $hooks =~ $matcher_re ]]
re2='(?s)^(?:'
[[ ${BASH_REMATCH[1]} == "$re2"* ]]
matcher="^(${BASH_REMATCH[1]#"$re2"}"
for name in run_command generate_imag generate_images generate_image_x mcp_ide-tools_lookup $'x\ny'; do
  [[ $name =~ $matcher ]]
done
[[ ! generate_image =~ $matcher ]]
[[ . -ef $root/workspace && -z $(ls -A) ]]
[[ $(<"$root/antigravity-cli/antigravity-oauth-token") == *'"access_token":"fake-access"'* ]]

rpc() {
  printf '%s\n' "{\"jsonrpc\":\"2.0\",\"id\":$1,\"result\":$2}"
}

while IFS= read -r line; do
  [[ $line =~ $method_re ]] || continue
  method=${BASH_REMATCH[1]}
  [[ $line =~ $id_re ]] || continue
  id=${BASH_REMATCH[1]}
  case $method in
    initialize) rpc "$id" '{"protocolVersion":1}' ;;
    session/new) rpc "$id" '{"sessionId":"img-session"}' ;;
    session/prompt)
      [[ $line == *'"sessionId":"img-session"'* ]]
      [[ $line == *'Call `generate_image` 2 times, one image per call,'* ]]
      [[ $line == *'\"Prompt\":\"a fox\"'* && $line == *'\"AspectRatio\":\"16:9\"'* ]]
      printf '%s\n' '{"jsonrpc":"2.0","id":"perm","method":"session/request_permission","params":{}}'
      IFS= read -r answer
      [[ $answer == *'"id":"perm"'* && $answer == *'"outcome":"cancelled"'* ]]
      brain=$root/antigravity-cli/brain/img-session
      mkdir -p "$brain"
      printf '\x89PNG\r\n\x1a\nsecond' >"$brain/image_2.png"
      printf '\x89PNG\r\n\x1a\nfirst' >"$brain/image_1.png"
      printf 'notes' >"$brain/task.md"
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"img-session","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Made two foxes."}}}}'
      rpc "$id" '{"stopReason":"end_turn"}'
      ;;
    *) exit 1 ;;
  esac
done
