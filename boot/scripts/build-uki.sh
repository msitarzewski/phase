#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Build a Phase Boot seed UKI. This tool never enrolls keys or writes to an ESP.
set -euo pipefail
umask 077
export LC_ALL=C TZ=UTC SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-0}

usage() {
    cat <<'EOF'
Usage: build-uki.sh --kernel vmlinuz --initramfs seed.img --cmdline 'OPTIONS'
                    --os-release FILE --stub systemd-stub.efi --output OUT.efi
                    [--sign-key db.key --sign-cert db.crt] [--backend ukify|objcopy]
       build-uki.sh --check-deps
       build-uki.sh --generate-owner-keys NEW_DIRECTORY

Supply a matching x86_64 or arm64 kernel and unsigned systemd EFI stub. The
seed must already contain /etc/phase/root.pub and /etc/phase/not-before.
Use phase-boot-x86_64.efi or phase-boot-arm64.efi for the output. Set
SOURCE_DATE_EPOCH and pin inputs and tool versions for repeatable assembly.
The default backend prefers ukify and falls back to GNU objcopy + objdump.
Signing requires both sbsign and sbverify. For reproducible RSA signatures
install faketime and specify a nonzero SOURCE_DATE_EPOCH within the signing
certificate's validity. Without the pair of signing arguments the UKI is
unsigned. Keep owner keys offline and off the ESP.
EOF
}

die() { printf 'build-uki: %s\n' "$*" >&2; exit 1; }
need() { command -v "$1" >/dev/null || die "missing dependency: $1"; }
input() { [ -f "$1" ] && [ -r "$1" ] && [ -s "$1" ] || die "missing or empty input: $1"; }

generate_owner_keys() {
    local dir=$1 name guid
    need openssl
    mkdir -m 700 -- "$dir" || die "use a new directory on private offline storage"
    if command -v cert-to-efi-sig-list >/dev/null; then
        guid=$(cat /proc/sys/kernel/random/uuid)
    fi
    for name in PK KEK db; do
        openssl req -new -x509 -newkey rsa:2048 -sha256 -nodes -days 3650 \
            -subj "/CN=Phase Boot Owner $name/" \
            -keyout "$dir/$name.key" -out "$dir/$name.crt"
        openssl x509 -in "$dir/$name.crt" -outform DER -out "$dir/$name.cer"
        if [ -n "${guid:-}" ]; then
            cert-to-efi-sig-list -g "$guid" "$dir/$name.crt" "$dir/$name.esl"
        fi
    done
    echo "Keep unencrypted .key files offline. Enroll public db and KEK first, PK last."
    if [ -z "${guid:-}" ]; then
        echo 'For ESL firmware use efitools: cert-to-efi-sig-list -g GUID db.crt db.esl (repeat for KEK and PK).'
    fi
}

kernel='' initrd='' cmdline='' osrel='' stub='' output='' key='' cert=''
backend=auto
check=no
allow_unsafe_cmdline=no
while [ "$#" -gt 0 ]; do
    case "$1" in
        --help|-h) usage; exit 0 ;;
        --check-deps) check=yes; shift; continue ;;
        --allow-unsafe-cmdline) allow_unsafe_cmdline=yes; shift; continue ;;
        --generate-owner-keys)
            [ "$#" = 2 ] || die "expected a new owner key directory"
            generate_owner_keys "$2"
            exit 0 ;;
        --kernel|--initramfs|--cmdline|--os-release|--stub|--output|--sign-key|--sign-cert|--backend)
            [ "$#" -ge 2 ] && [ -n "$2" ] || die "missing value for $1" ;;
        *) die "unknown option: $1 (see --help)" ;;
    esac
    case "$1" in
        --kernel) kernel=$2 ;;
        --initramfs) initrd=$2 ;;
        --cmdline) cmdline=$2 ;;
        --os-release) osrel=$2 ;;
        --stub) stub=$2 ;;
        --output) output=$2 ;;
        --sign-key) key=$2 ;;
        --sign-cert) cert=$2 ;;
        --backend) backend=$2 ;;
    esac
    shift 2
done

ukify=$(command -v ukify || true)
if [ -z "$ukify" ] && [ -x /usr/lib/systemd/ukify ]; then ukify=/usr/lib/systemd/ukify; fi
if [ "$backend" = auto ]; then
    if [ -n "$ukify" ]; then backend=ukify; else backend=objcopy; fi
fi
if [ -n "$key$cert" ]; then
    [ -n "$key" ] && [ -n "$cert" ] || die "--sign-key and --sign-cert must be supplied together"
    need sbsign
    need sbverify
fi
if [ "$check" = yes ]; then
    echo "Selected assembler: $backend"
    for tool in openssl cert-to-efi-sig-list sbsign sbverify faketime; do
        command -v "$tool" || echo "Optional tool unavailable: $tool"
    done
fi
case "$backend" in
    ukify) [ -n "$ukify" ] || die "ukify unavailable" ;;
    objcopy) need objcopy; need objdump; need awk ;;
    *) die "choose --backend ukify or objcopy" ;;
esac
need mktemp
if [ "$check" = yes ]; then exit 0; fi

case "$SOURCE_DATE_EPOCH" in *[!0-9]*) die "invalid SOURCE_DATE_EPOCH" ;; esac
[ -n "$cmdline" ] && [ -n "$output" ] || die "provide --cmdline and --output (see --help)"
if [ "$allow_unsafe_cmdline" != yes ]; then
    case " $cmdline " in
        *" phase.mode="* ) ;;
        *) die "UKI --cmdline must set phase.mode= (pass --allow-unsafe-cmdline to override)" ;;
    esac
    case " $cmdline " in
        *" phase.nowrite=true "* ) ;;
        *) die "UKI --cmdline must set phase.nowrite=true (pass --allow-unsafe-cmdline to override)" ;;
    esac
fi
[ ! -d "$output" ] || die "output must be an EFI file"
for file in "$stub" "$kernel" "$initrd" "$osrel" ${key:+"$key"} ${cert:+"$cert"}; do
    input "$file"
    [ ! "$output" -ef "$file" ] || die "output would overwrite an input"
done
work=$(mktemp -d -- "$(dirname -- "$output")/.phase-uki.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
printf '%s' "$cmdline" > "$work/cmdline"
unsigned=$work/unsigned.efi

# Derive non-overlapping virtual addresses from this PE stub. Fixed offsets
# break with nonzero ImageBase, large Wi-Fi seeds and different alignments.
assemble_objcopy() {
    local headers base size align name path address bytes flags
    headers=$(objdump -p -- "$stub" | awk '
        $1=="ImageBase" {base=$2}
        $1=="SizeOfImage" {size=$2}
        $1=="SectionAlignment" {align=$2}
        END {print base, size, align}')
    read -r base size align <<EOF
$headers
EOF
    [ -n "$base" ] && [ -n "$size" ] && [ -n "$align" ] || die "expected a supported PE/COFF EFI stub"
    align=$((16#$align))
    [ "$align" -gt 0 ] || die "invalid section alignment"
    address=$((16#$base + 16#$size))
    set -- --preserve-dates
    for name in .osrel .cmdline .initrd .linux; do
        flags=contents,alloc,load,readonly,data
        case "$name" in
            .osrel) path=$osrel ;;
            .cmdline) path=$work/cmdline ;;
            .initrd) path=$initrd ;;
            .linux) path=$kernel; flags=contents,alloc,load,readonly,code ;;
        esac
        address=$(((address + align - 1) / align * align))
        set -- "$@" --add-section "$name=$path" --change-section-vma "$name=$address" \
            --set-section-flags "$name=$flags"
        bytes=$(wc -c < "$path")
        address=$((address + bytes))
    done
    objcopy "$@" -- "$stub" "$unsigned"
}

if [ "$backend" = ukify ]; then
    # Ignore host configuration, including any site-local signing settings.
    "$ukify" build --config=/dev/null --stub="$stub" --linux="$kernel" \
        --initrd="$initrd" --cmdline="@$work/cmdline" --os-release="@$osrel" \
        --output="$unsigned"
else
    assemble_objcopy
fi

result=$unsigned
if [ -n "$key" ]; then
    result=$work/signed.efi
    set -- sbsign --key "$key" --cert "$cert" --output "$result" "$unsigned"
    # OpenSSL adds signingTime even when the UKI payload is byte-identical.
    # Scope the build timestamp to the signer. Verify with the real clock.
    if [ "$SOURCE_DATE_EPOCH" != 0 ] && command -v faketime >/dev/null; then
        stamp=$(date -u -d "@$SOURCE_DATE_EPOCH" '+%Y-%m-%d %H:%M:%S')
        faketime -f "$stamp" "$@"
    else
        echo "Signing with the current time. Only the unsigned UKI is reproducible." >&2
        "$@"
    fi
    sbverify --cert "$cert" "$result"
else
    echo 'Unsigned UKI. Sign it before deploying under Secure Boot.' >&2
fi
touch -d "@$SOURCE_DATE_EPOCH" "$result"
mv -f -- "$result" "$output"
printf 'Built %s with %s\n' "$output" "$backend"
