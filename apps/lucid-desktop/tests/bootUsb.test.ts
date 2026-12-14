import assert from "node:assert/strict";
import { describe, it } from "node:test";
import {
  bootUsbCanFlash,
  type BootImageInspection,
  type UsbDriveInfo,
} from "../src/lib/api.ts";

const VALID_IMAGE: BootImageInspection = {
  path: "/Users/alice/Downloads/phase-boot-x86_64-usb.img",
  file_name: "phase-boot-x86_64-usb.img",
  size_bytes: 135_283_200,
  sha256: "a".repeat(64),
  valid_gpt_uefi: true,
  partition_label: "PHASE_ESP",
  error: null,
};

const VALID_DRIVE: UsbDriveInfo = {
  device: "/dev/disk4",
  short_id: "disk4",
  name: "SanDisk Ultra",
  size_bytes: 32_000_000_000,
  protocol: "USB",
};

describe("Create Boot USB flash gate", () => {
  it("unlocks only when image is valid GPT UEFI, drive fits, and short ID matches", () => {
    assert.equal(bootUsbCanFlash(VALID_IMAGE, VALID_DRIVE, "disk4", false), true);
    assert.equal(bootUsbCanFlash(VALID_IMAGE, VALID_DRIVE, " DISK4 ", false), true);
    assert.equal(bootUsbCanFlash(VALID_IMAGE, VALID_DRIVE, "disk5", false), false);
    assert.equal(bootUsbCanFlash(VALID_IMAGE, VALID_DRIVE, "", false), false);
    assert.equal(bootUsbCanFlash(VALID_IMAGE, VALID_DRIVE, "disk4", true), false);
  });

  it("blocks invalid GPT images and drives smaller than the image", () => {
    const invalidImage: BootImageInspection = {
      ...VALID_IMAGE,
      valid_gpt_uefi: false,
      error: "Missing GPT header",
    };
    assert.equal(bootUsbCanFlash(invalidImage, VALID_DRIVE, "disk4", false), false);

    const tinyDrive: UsbDriveInfo = {
      ...VALID_DRIVE,
      size_bytes: VALID_IMAGE.size_bytes - 512,
    };
    assert.equal(bootUsbCanFlash(VALID_IMAGE, tinyDrive, "disk4", false), false);
    assert.equal(bootUsbCanFlash(null, VALID_DRIVE, "disk4", false), false);
    assert.equal(bootUsbCanFlash(VALID_IMAGE, null, "disk4", false), false);
  });
});
