#!/bin/sh
# Run as lucid in its private RuntimeDirectory. The boot signing key is
# unrelated to this per-boot, local-only receipt identity.
set -eu
umask 077
openssl genpkey -algorithm Ed25519 -outform DER -out node.der
openssl pkey -inform DER -in node.der -pubout -outform DER -out node.pub
# RFC 8410 PKCS#8 seed and SubjectPublicKeyInfo end in 32 raw octets.
[ "$(wc -c <node.der)" = 48 ] && [ "$(wc -c <node.pub)" = 44 ] || exit 1
tail -c 32 node.der > identity.key
rm node.der
pub=$(tail -c 32 node.pub | od -An -v -tx1 | tr -d ' \n')
module=/usr/lib/phase/sum.wasm
cid=$(sha256sum "$module" | cut -d' ' -f1)
blob=artifacts/blobs/$(printf %.2s "$cid")/$cid.bin
install -m600 -D "$module" "$blob"
chmod 700 artifacts
jq --arg pub "$pub" --arg cid "$cid" \
    '. + {listen_addrs: [], provide_wasm_enabled: true, authorized_submitters: [$pub],
          approved_module_cids: [$cid], share_wasm: false}' /etc/plasm/config.json > plasm.json
