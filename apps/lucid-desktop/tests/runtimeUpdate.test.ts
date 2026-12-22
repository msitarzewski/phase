import assert from "node:assert/strict";
import {
  autoDiscoverActive,
  runtimeUpdateButton,
  summarizeDetectedEngines,
} from "../src/lib/api.ts";
import { sourceLabel } from "../src/lib/format.ts";

// Run under both the native desktop suite and Vitest.
const { test } = process.env.VITEST ? await import("vitest") : await import("node:test");

const legacy = { installed_tag: "b12977", latest_tag: "b13526", update_available: true };

test("shows the available runtime upgrade and both release tags", () => {
  assert.deepEqual(runtimeUpdateButton(legacy, false, false), {
    label: "Update Runtime (b12977 → b13526)",
    disabled: false,
  });
});

test("keeps updates disabled in Tor mode and during an install", () => {
  assert.equal(runtimeUpdateButton(legacy, true, false)?.disabled, true);
  assert.equal(runtimeUpdateButton(legacy, false, true)?.disabled, true);
});

test("hides updates for older daemons and after upgrading", () => {
  assert.equal(runtimeUpdateButton({}, false, false), null);
  assert.equal(runtimeUpdateButton({ ...legacy, installed_tag: "b13526", update_available: false }, false, false), null);
});

test("formats source labels for all auto-discovered local inference engines", () => {
  assert.equal(sourceLabel("ollama"), "Ollama (on this device)");
  assert.equal(sourceLabel("lmstudio"), "LM Studio (on this device)");
  assert.equal(sourceLabel("huggingface"), "HuggingFace (on this device)");
  assert.equal(sourceLabel("llama.cpp"), "llama.cpp (on this device)");
  assert.equal(sourceLabel("jan"), "Jan (on this device)");
  assert.equal(sourceLabel("gpt4all"), "GPT4All (on this device)");
  assert.equal(sourceLabel("downloads"), "Downloads (on this device)");
  assert.equal(sourceLabel("public_pool"), "Public Pool");
});

test("autoDiscoverActive defaults false and prefers daemon status over cached probe", () => {
  assert.equal(autoDiscoverActive(null, null), false);
  assert.equal(autoDiscoverActive({}, { existing_inference: { auto_discover_enabled: true } }), true);
  assert.equal(
    autoDiscoverActive(
      { auto_discover_local_models: false },
      { existing_inference: { auto_discover_enabled: true } },
    ),
    false,
  );
  assert.equal(
    autoDiscoverActive(
      { auto_discover_local_models: true },
      { existing_inference: { auto_discover_enabled: false } },
    ),
    true,
  );
});

test("summarizeDetectedEngines formats running status and model counts cleanly", () => {
  assert.equal(summarizeDetectedEngines(null), null);
  assert.equal(
    summarizeDetectedEngines({
      ollama_running: false,
      ollama_version: null,
      ollama_store_found: false,
      lmstudio_store_found: false,
      detected_engines: [],
    }),
    null,
  );
  assert.equal(
    summarizeDetectedEngines({
      ollama_running: true,
      ollama_version: "0.7.0",
      ollama_store_found: true,
      lmstudio_store_found: true,
      lmstudio_running: false,
      auto_discover_enabled: true,
      detected_engines: [
        { id: "ollama", name: "Ollama", running: true, store_found: true, model_count: 1 },
        { id: "huggingface", name: "HuggingFace Hub", running: false, store_found: true, model_count: 3 },
        { id: "mlx", name: "MLX", running: false, store_found: false, binary_path: "/opt/homebrew/bin/mlx_lm.server", model_count: 0 },
      ],
    }),
    "Ollama (running, 1 model) · HuggingFace Hub (3 models) · MLX",
  );
});
