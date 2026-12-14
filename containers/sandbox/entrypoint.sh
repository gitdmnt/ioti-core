#!/bin/bash
# Entry of the sandbox in `network: public` mode (core/src/sandbox.rs). Runs as root with NET_ADMIN/SETUID/SETGID,
# blocks private destinations in the container's own netns, then drops everything and execs the command as the
# owner of /work. Fails closed: any error aborts before the command runs.
set -euo pipefail

BLOCK4=(10.0.0.0/8 172.16.0.0/12 192.168.0.0/16 169.254.0.0/16 127.0.0.0/8 100.64.0.0/10)
BLOCK6=(::1/128 fc00::/7 fe80::/10)

valid() { [[ $1 =~ ^[0-9a-fA-F.:]+(/[0-9]{1,3})?$ && $1 == *[.:]* ]]; }

allow=()   # "family cidr"
IFS=, read -ra extra <<<"${IOTI_ALLOW_CIDRS:-}"
for c in "${extra[@]}"; do
  [[ -z $c ]] && continue
  valid "$c" || { echo "ioti-sandbox: invalid allow cidr: $c" >&2; exit 126; }
  if [[ $c == *:* ]]; then allow+=("6 $c"); else allow+=("4 $c"); fi
done

# DNS: the resolvers in resolv.conf may sit in a private range (pasta/slirp gateway); allow port 53 to them only.
dns=()
if [[ -r /etc/resolv.conf ]]; then
  while read -r k v _; do
    [[ $k == nameserver ]] && valid "$v" && dns+=("$v")
  done </etc/resolv.conf
fi

setup() { # $1 = iptables command, $2 = family (4|6), rest = block list
  local ipt=$1 fam=$2; shift 2
  "$ipt" -w -F OUTPUT
  local d a
  for d in "${dns[@]}"; do
    [[ ( $d == *:* && $fam == 6 ) || ( $d != *:* && $fam == 4 ) ]] || continue
    "$ipt" -w -A OUTPUT -d "$d" -p udp --dport 53 -j ACCEPT
    "$ipt" -w -A OUTPUT -d "$d" -p tcp --dport 53 -j ACCEPT
  done
  for a in "${allow[@]}"; do
    [[ ${a%% *} == "$fam" ]] && "$ipt" -w -A OUTPUT -d "${a#* }" -j ACCEPT
  done
  local c
  for c in "$@"; do "$ipt" -w -A OUTPUT -d "$c" -j REJECT; done
}

setup iptables 4 "${BLOCK4[@]}"
setup ip6tables 6 "${BLOCK6[@]}"

uid=$(stat -c %u /work)
gid=$(stat -c %g /work)
exec setpriv --reuid="$uid" --regid="$gid" --clear-groups \
  --bounding-set=-all --inh-caps=-all --no-new-privs -- "$@"
