#!/bin/sh
# Run as lucid in its private RuntimeDirectory. The boot signing key is
# unrelated to this per-boot, local-only receipt identity.
#
# lucidd.service keeps this directory across restarts
# (RuntimeDirectoryPreserve=restart), so a Connected session or a contribution
# toggle keeps this boot's identity and pairings. Stopping the service removes
# the whole directory; the next start mints a fresh identity.
set -eu
umask 077
rm -f identity.pub node.der node.pub
if [ -s identity.key ] && [ "$(wc -c <identity.key)" = 32 ]; then
    # Reuse this boot's seed and derive its public key again (RFC 8410
    # PKCS#8 prefix + 32-byte seed) instead of trusting a stored copy.
    { printf '\060\056\002\001\000\060\005\006\003\053\145\160\004\042\004\040'; cat identity.key; } > node.der
else
    rm -f identity.key
    openssl genpkey -algorithm Ed25519 -outform DER -out node.der
    tail -c 32 node.der > identity.key
fi
openssl pkey -inform DER -in node.der -pubout -outform DER -out node.pub
# RFC 8410 PKCS#8 seed and SubjectPublicKeyInfo end in 32 raw octets.
[ "$(wc -c <node.der)" = 48 ] && [ "$(wc -c <node.pub)" = 44 ] || exit 1
tail -c 32 node.pub | od -An -v -tx1 | tr -d ' \n' > identity.pub
rm node.der node.pub
pub=$(cat identity.pub)
case $pub in *[!0-9a-f]*) exit 1 ;; esac
[ "${#pub}" = 64 ] || exit 1
module=/usr/lib/phase/sum.wasm
cid=$(sha256sum "$module" | cut -d' ' -f1)
blob=artifacts/blobs/$(printf %.2s "$cid")/$cid.bin
install -m600 -D "$module" "$blob"
chmod 700 artifacts

# Trusted Circle WASM sharing stays off unless the root console TUI ([A])
# wrote a request naming enrolled Trusted Circle keys. The lucid user cannot
# create root-owned files in /run.
cmdline_blocks_sharing() {
    # plasm's rule: any phase.mode but internet or local is Private; demo
    # boots and an unreadable command line never share either.
    [ -r /proc/cmdline ] || return 0
    tr ' ' '\n' </proc/cmdline | grep -E '^phase\.(mode|demo)=' |
        grep -Eqvx 'phase\.mode=(internet|local)'
}
share=false
circle='[]'
request=/run/phase-session/contribute.json
if [ -f "$request" ] && [ ! -L "$request" ] && [ "$(stat -c %u "$request")" = 0 ] &&
   ! cmdline_blocks_sharing; then
    # plasm refuses duplicate keys, so dedupe here rather than fail startup.
    if circle=$(jq -ce 'select(.share_wasm == true) | .circle_submitters
            | select(type == "array" and all(.[]; type == "string" and test("\\A[0-9a-f]{64}\\z")))
            | unique | select(length > 0 and length <= 128)' "$request" 2>/dev/null); then
        share=true
    else
        echo "prepare-wasm: ignoring contribution request (not a Trusted Circle grant); sharing stays off" >&2
        circle='[]'
    fi
fi
jq --arg pub "$pub" --arg cid "$cid" --argjson share "$share" --argjson circle "$circle" \
    '. + {listen_addrs: [], provide_wasm_enabled: true, authorized_submitters: [$pub],
          approved_module_cids: [$cid], share_wasm: $share, circle_submitters: $circle}' \
    /etc/plasm/config.json > plasm.json.tmp
mv -f plasm.json.tmp plasm.json
