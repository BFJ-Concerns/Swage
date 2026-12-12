<!--
  Devices: other machines an agent can work on. Each dials in to the gateway
  and offers the tools it can run in one folder. The list refreshes while the
  page is open, since a device comes and goes by itself.
-->
<script lang="ts">
  import { onMount } from "svelte";
  import { fetchOperatorOverview } from "../api/operator";
  import StatusBadge from "./StatusBadge.svelte";
  import { relativeTime } from "../utils/relative-time";
  import type { OperatorDeviceSummary } from "../protocol/OperatorDeviceSummary";

  const REFRESH_MS = 15_000;

  let devices = $state<OperatorDeviceSummary[] | null>(null);
  let error = $state<string | null>(null);
  let reading = $state(false);

  // One read at a time: a second answer arriving out of order would put an
  // older list, or an older failure, over the newer one.
  async function load(): Promise<void> {
    if (reading) return;
    reading = true;
    try {
      devices = (await fetchOperatorOverview()).devices;
      error = null;
    } catch (err) {
      error = err instanceof Error ? err.message : "The device list could not be read.";
    } finally {
      reading = false;
    }
  }

  onMount(() => {
    void load();
    const timer = window.setInterval(() => void load(), REFRESH_MS);
    return () => window.clearInterval(timer);
  });

  function presence(device: OperatorDeviceSummary): string {
    if (device.state === "connected") return "Connected now";
    if (device.last_seen_at) return `Last seen ${relativeTime(device.last_seen_at)}`;
    return "Has not connected yet";
  }
</script>

<section class="settings-group" aria-label="Attached devices">
  {#if error}
    <div class="notice error" role="alert"><span>{error}</span><button type="button" class="btn small" disabled={reading} onclick={() => void load()}>Try again</button></div>
  {/if}
  {#if devices === null && !error}
    <p class="settings-empty">Reading the device list…</p>
  {:else if devices && devices.length === 0}
    <p class="settings-empty">No devices are attached. An agent works on this machine only.</p>
  {:else if devices}
    <ul class="devices">
      {#each devices as device (device.device_id)}
        <li>
          <div class="device-line">
            <span class="device-name">{device.label ?? device.device_id}</span>
            <StatusBadge register={device.state === "connected" ? "calm" : "not-yet"} label={device.state === "connected" ? "Connected" : "Not connected"} />
            <span class="device-presence">{presence(device)}</span>
          </div>
          <dl>
            <div><dt>Works in</dt><dd><code>{device.workspace_root}</code></dd></div>
            {#if device.label}<div><dt>Device id</dt><dd><code>{device.device_id}</code></dd></div>{/if}
            <div><dt>Can run</dt><dd>{device.capabilities.length > 0 ? device.capabilities.join(", ") : "Nothing reported until it connects"}</dd></div>
          </dl>
        </li>
      {/each}
    </ul>
  {/if}
</section>

<section class="settings-group">
  <h2>Attach a device</h2>
  <p class="settings-group-lead">
    A device is attached from the command line: the gateway issues a one-time pairing code, the device redeems it,
    then runs <code>swage device connect</code> to dial in. Once attached it appears above, and a topic can be given
    a folder on it.
  </p>
  <p class="settings-group-lead">
    The steps are in the documentation under “Devices”, in “Registration and pairing”.
  </p>
</section>

<style>
  .devices {
    list-style: none;
  }

  .devices li {
    padding: var(--space-4) 0;
    border-top: var(--border);
  }

  .device-line {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: var(--space-2) var(--space-3);
  }

  .device-name {
    font-weight: 600;
  }

  .device-presence {
    margin-left: auto;
    color: var(--ink-mute);
    font-size: var(--font-label-md);
  }

  dl {
    display: grid;
    gap: var(--space-1);
    margin-top: var(--space-2);
    font-size: var(--font-body-sm);
  }

  dl div {
    display: grid;
    grid-template-columns: 7rem minmax(0, 1fr);
    gap: var(--space-3);
  }

  dt {
    color: var(--ink-mute);
  }

  dd {
    overflow-wrap: anywhere;
  }

  code {
    font-family: var(--font-mono);
    font-size: 0.92em;
  }
</style>
