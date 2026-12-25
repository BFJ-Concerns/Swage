<!--
  The pairing prompt a client sees when the gateway, bound beyond loopback,
  refuses it for want of its token. The person types the one-time code the
  operator issued on the gateway's machine; redeeming it sets the cookie the
  gateway reads from then on, and the page reloads into a paired session.
-->
<script lang="ts">
  import { forgetWhatIsKept } from "../kept-in-browser";
  import { pairClient } from "../protocol/client";
  import { markPaired, pairingRequired } from "../stores/access";

  let code = $state("");
  let error = $state<string | null>(null);
  let busy = $state(false);

  async function pair(event: SubmitEvent): Promise<void> {
    event.preventDefault();
    const trimmed = code.trim();
    if (!trimmed || busy) return;
    busy = true;
    error = null;
    try {
      await pairClient({ pairing_code: trimmed });
      // Whoever pairs a browser begins with nothing an earlier person wrote in it.
      await forgetWhatIsKept();
      markPaired();
      window.location.reload();
    } catch (err) {
      error = err instanceof Error ? err.message : "Pairing failed.";
    } finally {
      busy = false;
    }
  }
</script>

{#if $pairingRequired}
  <div class="pairing-backdrop" role="dialog" aria-modal="true" aria-labelledby="pairing-title">
    <form class="pairing-dialog" onsubmit={pair}>
      <h2 id="pairing-title">Pair this device</h2>
      <p>
        This gateway can be reached over the network, so it only lets in devices
        it has been paired with. On the machine the gateway runs on, or inside
        its container if it runs in one, run <code>swage gateway pair</code> and
        type the code it prints here within ten minutes. This device is then remembered and is not asked again.
      </p>
      <label>
        Pairing code
        <input
          class="input mono"
          aria-label="Pairing code"
          bind:value={code}
          placeholder="0000-0000"
          autocomplete="one-time-code"
          disabled={busy}
        />
      </label>
      {#if error}<p class="notice error pairing-error" role="alert"><span>{error}</span></p>{/if}
      <button type="submit" class="btn primary" disabled={busy || !code.trim()}>{busy ? "Pairing…" : "Pair this device"}</button>
    </form>
  </div>
{/if}

<style>
  .pairing-backdrop {
    position: fixed;
    inset: 0;
    z-index: 50;
    display: grid;
    place-items: center;
    padding: var(--space-4);
    background: color-mix(in srgb, var(--ground) 82%, transparent);
  }

  .pairing-dialog {
    display: grid;
    gap: var(--space-3);
    max-width: 28rem;
    padding: var(--space-5);
    border: var(--border-strong);
    border-radius: var(--radius);
    background: var(--surface);
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
    line-height: 1.55;
  }

  h2 {
    color: var(--ink);
    font-size: var(--font-title-2);
  }

  code {
    color: var(--ink);
    font-family: var(--font-mono);
  }

  label {
    display: grid;
    gap: var(--space-1);
    color: var(--ink);
    font-weight: 500;
  }

  .input {
    font-size: var(--font-body-lg);
    letter-spacing: 0.08em;
  }

  .btn {
    justify-self: start;
  }
</style>
