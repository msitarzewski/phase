import { mount, type Component } from "svelte";
import { listen } from "@tauri-apps/api/event";
import "./app.css";
import App from "./App.svelte";
import MonitorWindow from "./lib/MonitorWindow.svelte";
import PopoverWindow from "./lib/PopoverWindow.svelte";
import { applyDocumentTheme, lucidApi, type ThemePreference } from "./lib/api";

const target = document.getElementById("app");
if (!target) {
  throw new Error("Missing #app mount point");
}

void lucidApi
  .getTheme()
  .then((theme) => applyDocumentTheme(theme))
  .catch(() => {
    // Default to system theme if invoked outside Tauri.
  });

void listen<ThemePreference>("lucid-theme-changed", (event) => {
  applyDocumentTheme(event.payload);
}).catch(() => {
  // Ignore if running in plain browser preview.
});

const hash = window.location.hash;
const RootComponent: Component =
  hash === "#monitor" ? MonitorWindow : hash === "#popover" ? PopoverWindow : App;
mount(RootComponent, { target });
