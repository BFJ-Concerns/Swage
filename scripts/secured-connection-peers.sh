#!/usr/bin/env bash
# Stand up the four TLS peers a secured connection is proved against, drive a
# gateway on a fresh data root to each, and report from each peer's own record
# which key exchange and certificate the connection used.
#
#   scripts/secured-connection-peers.sh [path to the swage binary]
#
# The binary defaults to `debug/swage` under Cargo's target directory; build
# it first (`just build-dev`, or `cargo build -p swage-gateway --bin swage`).
#
# The peers are `openssl s_server` on loopback, with what the machine's
# OpenSSL offers:
#
#   post-quantum only   an ML-DSA-87 certificate, ML-KEM key exchange alone
#   both                ML-DSA-87 and ECDSA P-384 certificates, ML-KEM and
#                       hybrid exchanges beside every classical one
#   classical, P-384    an ECDSA P-384 certificate, P-384 or P-521 beside
#                       every other classical exchange
#   classical, neither  an ECDSA P-256 certificate, the classical exchanges
#                       other than P-384 and P-521
#
# A classical exchange is an elliptic-curve group: P-256, P-384, P-521,
# X25519, X448, the Brainpool curves and SM2, each where the OpenSSL offers
# it. Finite-field groups are left out: Swage reaches a server that offers only
# those by another handshake, which this does not drive.
#
# Each serves an OpenAI-compatible model listing. The gateway is given one
# provider for each peer and asked for each listing, which is an HTTPS
# connection it makes itself; no secure WebSocket link is driven. It trusts
# the peers' authorities through SSL_CERT_FILE in its own environment and
# nothing is added to the machine's trust store. A peer the installed OpenSSL
# cannot provide, because it offers no key or group the peer needs, is named
# and skipped.
#
# Everything runs in a directory of its own under $TMPDIR (or the directory
# SWAGE_PEERS_DIR names), which is kept with the peers' traces and the
# gateway's log for reading afterwards; the script says where. The gateway and
# the peers are stopped when it ends.
#
# Exit status: 0 when every peer the OpenSSL provides was started, the
# gateway read its whole listing, and the peer's record shows one handshake
# with the exchange and certificate the peer is there to prove: a
# post-quantum exchange and an ML-DSA signature for the first two peers, and
# a P-384 or P-521 exchange with an ECDSA P-384 or P-521 signature for the
# third. 1 otherwise, including when a certificate whose key the OpenSSL
# offers could not be made, when asking whether it offers a key failed
# for any reason but its saying it has no such algorithm, and when the OpenSSL provides no peer at all; 2
# when the gateway cannot start.

set -euo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
swage="${1:-}"
if [[ -z "$swage" ]]; then
  target="$(cargo metadata --no-deps --format-version 1 --manifest-path "$repo/Cargo.toml" |
    python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')"
  swage="$target/debug/swage"
fi
if [[ ! -x "$swage" ]]; then
  echo "no swage binary at $swage: build it with \`just build-dev\`, or name one" >&2
  exit 2
fi
command -v openssl >/dev/null || { echo "openssl is not installed" >&2; exit 2; }
command -v curl >/dev/null || { echo "curl is not installed" >&2; exit 2; }

work="${SWAGE_PEERS_DIR:-$(mktemp -d "${TMPDIR:-/tmp}/swage-peers.XXXXXX")}"
mkdir -p "$work"
echo "OpenSSL: $(openssl version)"
echo "Working in $work"

pids=()
gateway_pid=""
cleanup() {
  if [[ -n "$gateway_pid" ]]; then
    kill "$gateway_pid" 2>/dev/null || true
    wait "$gateway_pid" 2>/dev/null || true
  fi
  for pid in "${pids[@]}"; do
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  done
}
trap cleanup EXIT

free_port() {
  python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])'
}

# What the installed OpenSSL offers. An OpenSSL that cannot list its TLS
# groups is asked about each one: s_client refuses a group it does not know
# before it tries to connect.
if groups_offered="$(openssl list -tls-groups 2>/dev/null | tr ':' '\n')" &&
  [[ -n "$groups_offered" ]]; then
  offers_group() { grep -qix "$1" <<<"$groups_offered"; }
else
  echo "This OpenSSL does not list its TLS groups; asking it about each group"
  offers_group() {
    local said
    said="$(openssl s_client -groups "$1" -connect 127.0.0.1:9 </dev/null 2>&1)" || true
    ! grep -q 'SSL_CONF_cmd(-groups' <<<"$said"
  }
fi
# Whether the OpenSSL offers keys of the kind `$@` (genpkey arguments). It
# is taken not to only on its own word: genpkey's error saying the
# algorithm is unsupported or the curve invalid. Any other failure of the
# probe is recorded, with what OpenSSL said, and fails the run.
offers_key() {
  local said
  said="$(openssl genpkey "$@" -out /dev/null 2>&1)" && return 0
  grep -Eqi ':unsupported:|invalid curve|unknown (algorithm|curve)' <<<"$said" && return 1
  printf '%s: %s\n' "$*" "$(tr '\n' ' ' <<<"$said")" >>"$work/probe-failed"
  return 1
}

# Keep the groups of `$@` the OpenSSL offers, joined for `-groups`.
offered() {
  local kept=()
  for group in "$@"; do
    offers_group "$group" && kept+=("$group")
  done
  local IFS=:
  echo "${kept[*]}"
}

# A self-signed authority of key kind `$2` (genpkey arguments follow) issuing
# a certificate for 127.0.0.1 with a key of the same kind, under `$1`.
issue() {
  local name="$1"
  shift
  local dir="$work/certs/$name"
  mkdir -p "$dir"
  printf 'subjectAltName=IP:127.0.0.1\nbasicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\n' >"$dir/ext"
  if openssl genpkey "$@" -out "$dir/ca.key" 2>>"$dir/errors" &&
    openssl req -x509 -new -key "$dir/ca.key" -subj "/CN=$name authority" -days 2 \
      -addext basicConstraints=critical,CA:TRUE -addext keyUsage=critical,keyCertSign \
      -out "$dir/ca.pem" 2>>"$dir/errors" &&
    openssl genpkey "$@" -out "$dir/leaf.key" 2>>"$dir/errors" &&
    openssl req -new -key "$dir/leaf.key" -subj "/CN=127.0.0.1" -out "$dir/leaf.csr" 2>>"$dir/errors" &&
    openssl x509 -req -in "$dir/leaf.csr" -CA "$dir/ca.pem" -CAkey "$dir/ca.key" \
      -CAcreateserial -days 2 -extfile "$dir/ext" -out "$dir/leaf.pem" 2>>"$dir/errors"; then
    cat "$dir/ca.pem" >>"$work/authorities.pem"
  else
    echo "this OpenSSL could not make the $name certificate; see $dir/errors"
    return 1
  fi
}

# Certificates whose key the OpenSSL offers and that could not be made: a
# fault of this run, not something the machine cannot provide.
unmade=()
# Issue the certificate `$1` (genpkey arguments follow) where the OpenSSL
# offers its key, and print its directory.
certificate() {
  local name="$1"
  shift
  offers_key "$@" || return 0
  if issue "$name" "$@" >&2; then
    echo "$work/certs/$name"
  else
    echo "$name" >>"$work/unmade"
  fi
}

: >"$work/authorities.pem"
: >"$work/unmade"
: >"$work/probe-failed"
pq_certificate="$(certificate ml-dsa-87 -algorithm ML-DSA-87)"
p384_certificate="$(certificate p-384 -algorithm EC -pkeyopt ec_paramgen_curve:P-384)"
p256_certificate="$(certificate p-256 -algorithm EC -pkeyopt ec_paramgen_curve:P-256)"
mapfile -t unmade <"$work/unmade"
mapfile -t probe_failed <"$work/probe-failed"

# Every ML-KEM group this script knows, and any other the OpenSSL lists:
# each is a post-quantum exchange, alone or paired with a classical one.
pure_mlkem=(MLKEM1024 MLKEM768 MLKEM512)
hybrid_mlkem=(SecP384r1MLKEM1024 X25519MLKEM768 SecP256r1MLKEM768 curveSM2MLKEM768)
listed_mlkem=()
if [[ -n "${groups_offered:-}" ]]; then
  mapfile -t listed_mlkem < <(grep -i mlkem <<<"$groups_offered" |
    grep -vixF -f <(printf '%s\n' "${pure_mlkem[@]}" "${hybrid_mlkem[@]}") || true)
fi
# The classical exchanges: P-384 and P-521, and every other elliptic-curve
# group an OpenSSL may offer. Finite-field groups are left out, since Swage
# refuses a server that offers only those.
large_classical=(secp384r1 secp521r1)
other_classical=(X25519 secp256r1 X448 brainpoolP256r1tls13 brainpoolP384r1tls13
  brainpoolP512r1tls13 curveSM2)
pq_groups="$(offered "${pure_mlkem[@]}")"
mlkem_groups="$(offered "${hybrid_mlkem[@]}" "${listed_mlkem[@]}" "${pure_mlkem[@]}")"
large_groups="$(offered "${large_classical[@]}")"
other_groups="$(offered "${other_classical[@]}")"
classical_groups="$(offered "${large_classical[@]}" "${other_classical[@]}")"
both_groups="${mlkem_groups}:${classical_groups}"
p384_groups="$classical_groups"
neither_groups="$other_groups"

# name|groups|certificate arguments, or name|why the OpenSSL cannot provide it.
peers=()
if [[ -n "$pq_certificate" && -n "$pq_groups" ]]; then
  peers+=("post-quantum-only|$pq_groups|-cert $pq_certificate/leaf.pem -key $pq_certificate/leaf.key")
else
  peers+=("post-quantum-only|unavailable: this OpenSSL offers no ML-DSA key or no ML-KEM group")
fi
if [[ -n "$pq_certificate" && -n "$p384_certificate" && -n "$mlkem_groups" && -n "$classical_groups" ]]; then
  peers+=("post-quantum-and-classical|$both_groups|-cert $pq_certificate/leaf.pem -key $pq_certificate/leaf.key -dcert $p384_certificate/leaf.pem -dkey $p384_certificate/leaf.key")
else
  peers+=("post-quantum-and-classical|unavailable: this OpenSSL offers no ML-DSA key, no P-384 key, no ML-KEM group or no classical group")
fi
if [[ -n "$p384_certificate" && -n "$large_groups" ]]; then
  peers+=("classical-with-p-384|$p384_groups|-cert $p384_certificate/leaf.pem -key $p384_certificate/leaf.key")
else
  peers+=("classical-with-p-384|unavailable: this OpenSSL offers no P-384 key or no P-384 or P-521 group")
fi
if [[ -n "$p256_certificate" && -n "$neither_groups" ]]; then
  peers+=("classical-without-p-384-or-p-521|$neither_groups|-cert $p256_certificate/leaf.pem -key $p256_certificate/leaf.key")
else
  peers+=("classical-without-p-384-or-p-521|unavailable: this OpenSSL offers no P-256 key or no classical group but P-384 and P-521")
fi

failed=0
for failure in "${probe_failed[@]}"; do
  echo "asking this OpenSSL whether it offers the key $failure"
  failed=1
done
for name in "${unmade[@]}"; do
  echo "the $name certificate was NOT made though this OpenSSL offers its key; see $work/certs/$name/errors"
  failed=1
done

declare -A port_of=()
declare -A not_started=()
for peer in "${peers[@]}"; do
  IFS='|' read -r name groups certificate <<<"$peer"
  if [[ "$groups" == unavailable:* ]]; then
    continue
  fi
  port="$(free_port)"
  port_of[$name]="$port"
  www="$work/peers/$name"
  mkdir -p "$www/v1"
  printf '{"object":"list","data":[{"id":"%s-model","object":"model","owned_by":"peer"}]}' \
    "$name" >"$www/v1/models"
  # shellcheck disable=SC2086 # the certificate arguments are words
  (cd "$www" && exec openssl s_server -accept "127.0.0.1:$port" -tls1_3 \
    -groups "$groups" $certificate -WWW -trace -msgfile "$work/peers/$name.trace") \
    >"$work/peers/$name.log" 2>&1 &
  pids+=("$!")
  echo "peer $name on 127.0.0.1:$port, groups $groups"
done

for _ in $(seq 50); do
  ready=1
  for name in "${!port_of[@]}"; do
    grep -q ACCEPT "$work/peers/$name.log" 2>/dev/null || ready=0
  done
  ((ready)) && break
  sleep 0.1
done
# A peer the OpenSSL was thought to provide that is not listening is named
# with the last thing its server said, and the gateway is not sent to it.
for name in "${!port_of[@]}"; do
  if ! grep -q ACCEPT "$work/peers/$name.log" 2>/dev/null; then
    not_started[$name]="$(tail -n 1 "$work/peers/$name.log" 2>/dev/null)"
    unset 'port_of[$name]'
  fi
done

# What became of a peer no connection is made to, or nothing.
unconnected() {
  local name="$1" groups="$2"
  if [[ "$groups" == unavailable:* ]]; then
    echo "$name: not provided, ${groups#unavailable: }"
  elif [[ -v "not_started[$name]" ]]; then
    echo "$name: NOT started, its server said: ${not_started[$name]:-nothing}; see $work/peers/$name.log"
  else
    return 1
  fi
}

if ((${#port_of[@]} == 0)); then
  for peer in "${peers[@]}"; do
    IFS='|' read -r name groups _ <<<"$peer"
    unconnected "$name" "$groups" || true
  done
  echo "No peer runs, so the gateway was not started." >&2
  exit 1
fi

home="$work/home"
mkdir -p "$home" "$work/run"
gateway_port="$(free_port)"
# The default provider is any peer that runs; the listings name each one.
{
  echo '[providers]'
  printf 'default = "%s"\n' "$(printf '%s\n' "${!port_of[@]}" | sort | head -1)"
  for name in "${!port_of[@]}"; do
    printf '\n[providers.entries.%s]\nprotocol = "openai"\nbase_url = "https://127.0.0.1:%s/v1"\n' \
      "$name" "${port_of[$name]}"
  done
} >"$home/config.toml"

env SWAGE_HOME="$home" XDG_RUNTIME_DIR="$work/run" SSL_CERT_FILE="$work/authorities.pem" \
  "$swage" gateway start --foreground --host 127.0.0.1 --port "$gateway_port" \
  >"$work/gateway.log" 2>&1 &
gateway_pid="$!"
for _ in $(seq 600); do
  curl -sf "http://127.0.0.1:$gateway_port/api/health" >/dev/null && break
  kill -0 "$gateway_pid" 2>/dev/null || { echo "the gateway stopped; see $work/gateway.log" >&2; exit 2; }
  sleep 0.2
done
echo "gateway on 127.0.0.1:$gateway_port, data root $home"

# Whether the gateway's answer `$2` is the whole listing of provider `$1`:
# JSON that parses, for that provider, naming its model.
listed() {
  python3 -c '
import json, sys
name, body = sys.argv[1], sys.argv[2]
try:
    listing = json.loads(body)
except ValueError:
    sys.exit(1)
ids = [model.get("id") for model in listing.get("models", []) if isinstance(model, dict)]
sys.exit(0 if listing.get("provider_id") == name and f"{name}-model" in ids else 1)
' "$1" "$2"
}

# The group and signature scheme of each handshake the peer's trace records.
handshakes() {
  [[ -f "$1" ]] || return 0
  awk '
    /ServerHello, Length/ { hello = 1 }
    hello && /NamedGroup:/ { sub(/.*NamedGroup: /, ""); group = $1; hello = 0 }
    /CertificateVerify, Length/ { verify = 1 }
    verify && /Signature Algorithm:/ { sub(/.*Signature Algorithm: /, ""); scheme = $1; verify = 0 }
    /Finished, Length/ && group != "" && scheme != "" { print group " " scheme; group = ""; scheme = "" }
  ' "$1" | sort -u
}

echo
for peer in "${peers[@]}"; do
  IFS='|' read -r name groups _ <<<"$peer"
  if unconnected "$name" "$groups"; then
    [[ -v "not_started[$name]" ]] && failed=1
    continue
  fi
  listing="$(curl -sf -X POST "http://127.0.0.1:$gateway_port/api/settings/providers/$name/models/refresh" 2>&1)" ||
    listing="the gateway refused the listing: ${listing:-no answer}"
  if listed "$name" "$listing"; then
    connected="connected, listed $name-model"
  else
    connected="NOT connected: $listing"
    failed=1
  fi
  recorded="$(handshakes "$work/peers/$name.trace")"
  echo "$name: $connected; the peer's record: $(paste -sd ',' - <<<"$recorded" | sed 's/^$/no completed handshake/')"
  # Each line is one handshake's group and signature, so a match is both
  # found in the same handshake.
  case "$name" in
    post-quantum-only | post-quantum-and-classical)
      grep -Eq '^[^ ]*MLKEM[^ ]* mldsa' <<<"$recorded" ||
        { echo "  the record shows no handshake with a post-quantum exchange and certificate"; failed=1; } ;;
    classical-with-p-384)
      grep -Eq '^secp(384|521)r1 ecdsa_secp(384|521)r1' <<<"$recorded" ||
        { echo "  the record shows no handshake on P-384 or P-521"; failed=1; } ;;
  esac
done

echo
echo "Traces, certificates and the gateway's log are in $work"
exit "$failed"
