import { mount } from "svelte";
import "./app.css";
import App from "./App.svelte";
import MonitorWindow from "./lib/MonitorWindow.svelte";

const target = document.getElementById("app");
if (!target) {
  throw new Error("Missing #app mount point");
}

const isMonitor = window.location.hash === "#monitor";
mount(isMonitor ? MonitorWindow : App, { target });
