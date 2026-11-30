import { mount } from "svelte";
import "./app.css";
import App from "./App.svelte";
import MonitorWindow from "./lib/MonitorWindow.svelte";
import PopoverWindow from "./lib/PopoverWindow.svelte";

const target = document.getElementById("app");
if (!target) {
  throw new Error("Missing #app mount point");
}

const hash = window.location.hash;
const RootComponent =
  hash === "#monitor" ? MonitorWindow : hash === "#popover" ? PopoverWindow : App;
mount(RootComponent, { target });
