# M7 — Docs, Threat Model, and Secure Boot

## Objective

Protect the seed before it verifies a network target. The builder produces
one EFI executable from a matching systemd stub, kernel, seed initramfs,
command line and OS release file. A signed UKI binds those inputs together.
The manifest's Ed25519 root, the Desktop USB signing pin and UEFI's X.509
trust databases serve separate purposes.

See the [boot architecture](../../../boot/docs/ARCHITECTURE.md) and
[threat model](../../../boot/docs/THREAT-MODEL.md) for the trust boundaries
after the seed starts. The builder does not alter firmware, boot entries or
the USB disk image.

## Prepare the build

Use a trusted Debian 13 builder matching the target architecture. From the
repository root, install the Linux build tools and check availability.

```bash
sudo apt-get install systemd-boot-efi systemd-ukify binutils sbsigntool \
    openssl efitools faketime cpio gzip
builder=boot/scripts/build-uki.sh
"$builder" --help
"$builder" --check-deps
```

Use `make -C boot usb-lab` for the x86_64 **lab** kernel and seed
(`boot/Makefile:629-648`). The lab signer is local. A public Internet
release requires a separately provisioned seed and matching signed services.
For ARM64 VM qualification, use `make -C boot lab ARCH=arm64` and the
`boot/build/arm64` directory. Select `linuxaa64.efi.stub` and
`vmlinuz-arm64` on that builder. The removable firmware filenames are
`BOOTX64.EFI` and `BOOTAA64.EFI` respectively.

Before signing, compare the embedded root against the approved public key
obtained independently from the release custodian. Inspect the seed's
decimal UTC floor and reject values below `1735689600`. The build script
packages the supplied archive unchanged. It cannot choose the trusted root
for the operator.

```bash
set -euo pipefail
inputs=boot/build/x86_64-usb
seed="$inputs/seed.img"
gzip -dc "$seed" | cpio -it | grep -E '(^|/)etc/phase/(root.pub|not-before)$'
gzip -dc "$seed" | cpio -i --to-stdout 'etc/phase/root.pub' | sha256sum
gzip -dc "$seed" | cpio -i --to-stdout 'etc/phase/not-before'
```

## Generate owner keys

For a dedicated qualification machine, choose **new**, private storage
outside the checkout on an offline signer. The helper refuses an existing
directory. It generates independent RSA PK, KEK and db key pairs with
OpenSSL, PEM certificates (`.crt`), DER certificates (`.cer`) and, with
efitools installed, EFI signature lists (`.esl`).

```bash
keys="$HOME/phase-boot-owner"
"$builder" --generate-owner-keys "$keys"
for role in PK KEK db; do
    openssl x509 -in "$keys/$role.crt" -noout -subject -dates -fingerprint -sha256
done
```

Keep the **unencrypted** `.key` files on protected offline storage. The
directory is mode `0700` and the files are private. Back up PK and KEK
separately from routine signing. Transfer only public enrollment material
and the final UKI to the test machine. If ESL conversion is needed later,
use `cert-to-efi-sig-list -g "$(uuidgen)" db.crt db.esl` in the certificate
directory and repeat for KEK and PK. Follow the firmware's required
certificate or signature-list format.

## Build and verify the UKI

This example boots Private recovery for the first hardware check without
requiring a provider. Run it on a Debian 13 builder with a pinned copy of
the matching OS metadata. Record the chosen build epoch and use that same
value, inside the db certificate lifetime, for repeat builds.

```bash
export SOURCE_DATE_EPOCH="$(date -u +%s)"
out=phase-boot-x86_64.efi
cmdline='console=ttyS0,115200 console=tty0 phase.mode=private phase.nowrite=true phase.cache=false ro'
"$builder" \
    --kernel "$inputs/kernel/vmlinuz-x86_64" \
    --initramfs "$seed" \
    --cmdline "$cmdline" \
    --os-release /etc/os-release \
    --stub /usr/lib/systemd/boot/efi/linuxx64.efi.stub \
    --output "$out" \
    --sign-key "$keys/db.key" --sign-cert "$keys/db.crt"
ukify inspect "$out"
sbverify --list "$out"
sbverify --cert "$keys/db.crt" "$out"
sha256sum "$out"
```

Inspect `.osrel`, `.cmdline`, `.linux` and `.initrd`. Record the output
digest and certificate fingerprint. For a second networked test, rebuild
and sign with the provisioned Internet seed, an independent output name and
`console=ttyS0,115200 console=tty0 phase.mode=internet phase.channel=stable phase.nowrite=true phase.cache=false ro`.
Use `ttyAMA0` for the ARM64 VM serial console. Keep secrets out of the
embedded command line. A change to any embedded input requires a new signature.

- The default [ukify build](https://manpages.debian.org/trixie/systemd-ukify/ukify.1.en.html)
  path ignores implicit host configuration. Prefer it for shim because it
  handles SBAT metadata. The fallback derives section addresses from the
  stub's PE image base, image size and section alignment. It requires GNU
  binutils with support for the target PE format.
- Use `--backend ukify` or `--backend objcopy` to pin the assembler. Fix
  all input bytes and tool versions. Rebuild with the same arguments and
  changed output name, then run `cmp` on both outputs. Different assemblers
  can produce different layouts.
- With a nonzero `SOURCE_DATE_EPOCH` and `faketime` the builder fixes the
  RSA signing time for `sbsign` only. `sbverify` uses the actual clock.
  Without both conditions only unsigned assembly is reproducible. Omit
  both signing flags for an unsigned comparison artifact. A missing half
  of the signing pair or a verification failure stops publication.

## Owner-enrolled Secure Boot checklist

Use a dedicated test device with recovery access. Key changes can prevent
other operating systems or option ROMs from starting. Consult the platform
vendor before changing a shared or managed device.

- [ ] Save existing firmware keys, boot entries and disk-encryption recovery
  material. Confirm that restoring vendor defaults works. Preserve existing
  trust needed by other software and retain the revocation database `dbx`.
- [ ] In the firmware's supported custom enrollment flow, confirm Setup Mode
  if replacing the platform trust hierarchy. Enroll the **db** signing
  certificate, then **KEK** for database updates, then **PK** for platform
  ownership. Check every fingerprint against the offline record. Enrolling
  PK exits Setup Mode under the [UEFI specification](https://uefi.org/specs/UEFI/2.10/32_Secure_Boot_and_Driver_Signing.html).
- [ ] For a separate test ESP, place the signed UKI at the matching
  `EFI/BOOT/BOOTX64.EFI` or `EFI/BOOT/BOOTAA64.EFI` path. Alternatively use
  a trusted systemd-boot loader and put the UKI in `EFI/Linux/`. All
  executed loaders must be trusted. Leave the recovery disk intact.
- [ ] Enable Secure Boot, verify User Mode and boot the signed Private UKI.
  Check `mokutil --sb-state` on an installed Linux system with EFI variable
  access and inspect `/sys/kernel/security/lockdown` in the running kernel
  when securityfs is mounted. Record the active policy in brackets.
- [ ] Confirm that a separate unsigned test UKI is refused. A valid
  `sbverify` result proves the file matches a certificate. Firmware also
  applies its enrollment, architecture and revocation policies.
- [ ] Boot the signed network profile. Check the signed time result,
  manifest and both artifact hashes, changed boot ID after `kexec`,
  read-only SquashFS, RAM overlay and the console's local receipt. Verify
  that contribution remains off. Test an untrusted target on disposable
  test media and confirm that it never executes.

## Kernel lockdown and the second kernel

The first kernel's [lockdown policy](https://manpages.debian.org/trixie/manpages/kernel_lockdown.7.en.html)
can deny the legacy `kexec_load` syscall. The seed tries `kexec -l` and
then `kexec -s -l` (`boot/initramfs/init:349-355`).
[The `-s` switch](https://manpages.debian.org/trixie/kexec-tools/kexec.8.en.html)
forces `kexec_file_load`. It needs kernel support, a supported image format
and a target kernel signature accepted by the running kernel's keyrings.
Signing the outer UKI does not sign the downloaded target. The Phase manifest
protects the target initramfs independently.

For a refusal, inspect the kernel log for lockdown or key rejection and
check the target's PE signature, keyring trust and `CONFIG_KEXEC_FILE`.
Use a distribution-signed target trusted by the seed or provision the
appropriate target signing certificate. Sign the target **before** generating
the manifest hashes. Leave lockdown enabled. A firmware db or MOK entry
alone does not guarantee the running kernel will accept that key for kexec.

## Debian shim path

Where factory trust must be retained, use the distribution's current
Microsoft-signed `shim-signed` with the matching Debian-signed second
stage and MokManager. Confirm the firmware permits the applicable
third-party UEFI CA and the chain passes current dbx and SBAT policy.
Follow [Debian Secure Boot guidance](https://wiki.debian.org/SecureBoot).

1. On the installed Debian system, request enrollment of the public DER
   certificate with `sudo mokutil --import db.cer`. Confirm its fingerprint
   in MokManager on the next local reboot.
2. Check `mokutil --test-key db.cer` and `mokutil --sb-state`. Boot through
   shim and a signed loader that honors shim verification, for example a
   Debian-signed GRUB chainloader entry for the signed UKI.
3. Repeat the signed and unsigned boot checks and the second-kernel test.
   MOK trust is local to the shim chain. Direct firmware launch bypasses it.

## Qualification record

Record the firmware version, architecture, enrollment path, input digests,
tool versions, build epoch, UKI digest, certificate fingerprints and both
positive and negative test results. Exclude private material, network
identifiers and credentials. A reproducible, verified file is a build
result. Hardware acceptance requires the boot checklist above.
