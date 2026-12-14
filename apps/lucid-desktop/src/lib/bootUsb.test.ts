import { clearMocks, mockIPC } from "@tauri-apps/api/mocks";
import { bootUsbCanFlash, lucidApi, type BootImageInspection } from "./api.ts";

// Run with Vitest --globals. Desktop's production tsconfig excludes test runner types.
declare function test(name: string, run: () => Promise<void>): void;
declare function assert(condition: unknown, message?: string): asserts condition;

const image: BootImageInspection = {
  file_name: "phase-boot-x86_64-usb.img",
  path: "/boot-images/phase-boot-x86_64-usb.img",
  size_bytes: 135_266_304,
  valid_gpt_uefi: true,
  sha256: "ab".repeat(32),
  error: null,
  partition_label: "PHASE_ESP",
};

async function withDesktop(run: () => Promise<void>) {
  const previous = Object.getOwnPropertyDescriptor(globalThis, "window");
  Object.defineProperty(globalThis, "window", { configurable: true, value: {} });
  try {
    await run();
  } finally {
    clearMocks();
    if (previous) Object.defineProperty(globalThis, "window", previous);
    else Reflect.deleteProperty(globalThis, "window");
  }
}

test("only a native signed download earns the verified badge", () =>
  withDesktop(async () => {
    const calls: string[] = [];
    mockIPC((command, args) => {
      calls.push(command);
      if (command === "download_verified_boot_image") {
        assert(Object.keys(args ?? {}).length === 0, "no URL or key from the WebView");
      }
      return image;
    });
    const release = await lucidApi.downloadVerifiedBootImage();
    assert(release.releaseVerified && release.sha256 === image.sha256);
    const local = await lucidApi.inspectBootUsbImage(image.path);
    assert(!local.releaseVerified);
    assert(calls.join() === "download_verified_boot_image,inspect_boot_usb_image");
  }));

test("offline, rejected and malformed responses cannot select an image", () =>
  withDesktop(async () => {
    for (const response of ["Offline", "Signature mismatch", { ...image, valid_gpt_uefi: false }, { ...image, sha256: "" }]) {
      mockIPC(() => {
        if (typeof response === "string") throw new Error(response);
        return response;
      });
      const result = await lucidApi.downloadVerifiedBootImage().catch((err: Error) => err);
      assert(result instanceof Error);
      if (typeof response === "string") assert(result.message === response);
    }
  }));

test("a verified release still requires an idle writer, confirmation and the selected digest", () =>
  withDesktop(async () => {
    const drive = { device: "/dev/disk4", short_id: "disk4", name: "USB", size_bytes: image.size_bytes, protocol: "USB" };
    const release = { ...image, releaseVerified: true };
    assert(!bootUsbCanFlash(release, drive, drive.short_id, true));
    assert(!bootUsbCanFlash(release, drive, "", false));
    assert(bootUsbCanFlash(release, drive, drive.short_id, false));
    let called = false;
    mockIPC((command, args) => {
      assert(command === "write_boot_usb_image");
      assert(args && "expectedSha256" in args && args.expectedSha256 === release.sha256);
      called = true;
    });
    await lucidApi.writeBootUsbImage({
      imagePath: release.path, expectedSha256: release.sha256, device: drive.device,
      confirmShortId: drive.short_id, allowLarge: false, ejectAfter: true,
    });
    assert(called);
  }));
