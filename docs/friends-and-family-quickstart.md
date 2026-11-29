# LUCID Friends & Family Quickstart

Start with LUCID, join a trusted friend's circle, and send your first chat in
about a minute. You do not need Open WebUI or any command-line setup.

> **Only accept installers and invitations from people you trust.** A circle
> invitation is a secret key to a private group. Never post one publicly.

> **Using the `v0.2.0-rc12` download?** The newest published GitHub Release is
> currently `v0.2.0-rc12`. The Prompt Queue, floating Activity Monitor
> (`Metrics | Flow`), Context Window selector (`8K–256K`), Quantized KV Cache
> (`q8_0`), in-app Software Updates, signed Windows Desktop `.exe` installer,
> Native Tool Calling, and Discrete Slice Quorum are on `main` and **aren't in
> the `rc12` download**. Don't reinstall `rc12` looking for them—they will ship
> in the next tagged release (or build from `main`).

## 1. Install LUCID (about 30 seconds)

Download the file for your computer from the
[LUCID Releases page](https://github.com/msitarzewski/phase/releases).

### macOS with Apple Silicon

1. Open the `.dmg` file and drag **LUCID** into **Applications**.
2. Open **LUCID** from Applications. Release builds are signed with an Apple
   Developer ID certificate and Apple-notarized, so they open cleanly without
   Gatekeeper warnings.

### Windows 11 / 10 (x86_64)

1. Download the signed `LUCID-<version>-x86_64-pc-windows-msvc-setup.exe` from
   [GitHub Releases](https://github.com/msitarzewski/phase/releases).
2. Run the setup wizard—it installs for your account with **no administrator /
   UAC prompt** and registers `lucid://` links and `.lucidinvite` files.
3. Open **LUCID** from Start.

Prefer PowerShell? This works on built-in Windows PowerShell 5.1 (including
Windows 11 Home) as well as PowerShell 7:

```powershell
Invoke-WebRequest -UseBasicParsing -Uri https://raw.githubusercontent.com/msitarzewski/phase/main/scripts/install-lucid.ps1 -OutFile .\install-lucid.ps1
powershell -NoProfile -ExecutionPolicy Bypass -File .\install-lucid.ps1 -Desktop
```

Add `-Silent` for unattended setup or `-Tag <release-tag>` to select a specific
release. Omit `-Desktop` to install only the standalone `lucidd.exe` CLI.

### Ubuntu

1. Download the `.deb` file.
2. Double-click it to open the Software installer, or run:

   ```bash
   sudo apt install ./LUCID_*.deb
   ```

3. Open **LUCID** from your applications list.

### Other Linux (CLI)

Use the verified command-line installer. It chooses the right Linux release,
downloads `SHA256SUMS.txt`, checks the archive, and only then installs it:

```bash
curl -fsSLo install-lucid.sh \
  https://raw.githubusercontent.com/msitarzewski/phase/main/scripts/install-lucid.sh
bash install-lucid.sh
```

To install a particular release, add `--tag <release-tag>`.

## 2. Join your friend's circle (about 5 seconds)

1. Ask your friend to send you a private `lucid://join/...` invitation.
2. Click or tap the invitation on the same device where LUCID is installed.
3. When LUCID opens, review the circle request and choose **Join**.
4. Wait for the connected message. A normal join takes about 3–6 seconds.

If your operating system does not recognize the link, open LUCID and paste it
into **Join Invite**.

## 3. Chat inside LUCID (about 10 seconds)

1. Select an available model in LUCID.
2. Open **Chat**. The Chat window is built into the app; Open WebUI is not
   required.
3. Type a message and press Enter or choose **Send**.
4. Leave **Local Only** on if the request must stay on your own computer. Turn
   it off only when you intentionally want the approved circle to serve it.

### When several people chat at once (Prompt Queue)

If your friend's GPU is already answering someone else's message, LUCID lines
your prompt up fairly instead of dropping it. You will see **`Waiting for an
open slot (position N of M)`** right in Chat—and clicking **Stop** cancels your
wait and frees your spot immediately.

### Watch what is happening (Activity Monitor)

Click **Monitor** in the top bar anytime to open the floating **Activity
Monitor**. Switch between **Metrics** (live throughput and queue counters) and
**Flow** (a live map showing whether traffic is running on **This Device**, a
**Helper**, or an invited peer—and whether the connection is **direct** or
**relayed**). Activity Monitor never shows prompts, replies, PeerIds, or IPs.

### Need more room for long chats or coding tools?

Open **Settings & Safety (⚙) → Context Window**:

- **8K (Default)** — fast and light for everyday chat.
- **32K (Coding)** — recommended if you connect coding agents like **Pi** or
  **OpenCode** (see [Connect Open WebUI, Pi and OpenCode](../site/help/apps-and-agents.md)).
- **64K – 256K** — for very long documents on high-memory machines (128K–256K
  uses ~16–64+ GiB extra RAM/VRAM).

Running tight on memory at `32K–256K`? Check **Quantized KV Cache (`q8_0`)**
right below **Context Window** (off by default). It cuts KV cache RAM roughly in
half—so much more context fits on your GPU or cluster slices—and automatically
rolls back if restarting the local engine fails.

### Pooling big models with friends (Slice Quorum)

Want to run a model that is too big for one computer? Open **Cluster** in the
top bar and turn on **Participate in Tier 1** on machines you fully trust.
LUCID automatically divides large models into uniform ~3 GiB **slices** across
your device and online helpers:

- While helpers are coming online, **Cluster → Slice Quorum** shows live
  progress—for example, **`7 / 10 slices online — waiting for 3 more`**—and
  hides the model from chat until every slice is ready.
- As soon as all required slices are online, the model goes live automatically
  (**`10 / 10 slices ready`**).
- Every helper can cap how much memory it shares (**Share up to X GB as
  helper**, set to **`Auto`** by default).

See [Pool GPUs across machines](../site/help/trusted-circle-sharding.md) for
the full guide and trust boundary.

### Keeping LUCID up to date

When a new version ships, an **Update** button appears in the top bar (or open
**Settings & Safety (⚙) → Software Updates → Check Now**). LUCID checks
SHA-256 and platform code signatures (Apple Developer ID + Gatekeeper on macOS;
Authenticode + RFC 3161 + pinned release publisher on Windows) before
installing.

## Optional: safely share a model

Sharing is **off by default**. LUCID asks before it makes your model or hardware
available.

To share:

1. Choose a model stored on your computer.
2. Select **Provide** and read the permission prompt.
3. Turn sharing on only if you want invited circle members to use it.

LUCID can auto-pause sharing on battery power or high device temperature. You
can pause or stop providing at any time. Pausing returns your hardware to
private use; it does not revoke an already completed response.

## Trust & privacy: in plain English

- **Your friend can see the prompt on a serving GPU.** If you send a request to
  a friend's device, that GPU's operator and software receive the prompt and
  response. Transport encryption and receipt verification do not hide plaintext
  from the machine doing the work.
- **Local Only is a routing boundary.** It keeps the chat request from being
  sent to a remote peer. It is the right choice for a message that must not
  leave your computer.
- **`trusted-circle-sharded` is not “private cloud.”** It means the approved
  circle split the work across trusted devices. Trust each approved operator
  and device as you would a single serving GPU.
- **Receipt verification is attribution, not correctness proof.** It checks
  that a serving identity signed the delivered output and transcript. It does
  not prove the peer ran the exact model correctly.
- **Invitations are private.** Do not paste a `lucid://join/...` link into a
  public chat, ticket, screenshot, or social post. Ask your friend for a new
  invitation if one was exposed.

## If it does not work

- Confirm you opened the installer from the official Releases page.
- Confirm the invitation was copied completely and is still private.
- Keep the LUCID window open until the Join confirmation appears.
- Ask the circle owner whether the invitation expired or has already been used.
- For sensitive prompts, stop and enable **Local Only** before retrying.
