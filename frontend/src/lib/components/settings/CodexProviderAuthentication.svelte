<!--
  Signing a Codex provider in to a ChatGPT account. Codex holds the sign-in
  and refreshes it; this row starts it, shows where it stands, and ends it.
-->
<script lang="ts">
  import type { ProviderSignInState } from "../../protocol/ProviderSignInState";

  interface Props {
    providerId: string;
    saved: boolean;
    state: ProviderSignInState | undefined;
    deviceCode: { code: string; verificationUrl: string } | null;
    onbegin: (id: string, method: "browser" | "device_code") => void;
    oncheck: (id: string) => void;
    oncopy: () => void;
    onend: (id: string) => void;
  }

  let { providerId, saved, state, deviceCode, onbegin, oncheck, oncopy, onend }: Props = $props();
</script>

<div class="setting">
  <div class="setting-text">ChatGPT account<small>This provider uses a ChatGPT sign-in in place of a key. Codex keeps the sign-in fresh.</small></div>
  <div class="setting-control stack">
    {#if state?.status === "signed_in"}
      <div class="signed-in">
        <span class="credential-status set">Signed in{state.account?.email ? ` as ${state.account.email}` : ""}</span>
        <button type="button" class="btn small secondary" onclick={() => onend(providerId)}>Sign out</button>
      </div>
    {:else}
      {#if state?.status === "signing_in"}
        <p class="sign-in-guidance">Finish signing in in the tab that opened. Swage checks every few seconds; “Check now” checks at once.</p>
      {:else if state?.status === "expired"}
        <p class="sign-in-guidance warning">The ChatGPT sign-in has expired. Sign in again to use this provider's models.</p>
      {/if}
      <div class="opt-row">
        <button type="button" class="btn small secondary" disabled={!saved} onclick={() => onbegin(providerId, "browser")}>Sign in with browser</button>
        <button type="button" class="btn small secondary" disabled={!saved} onclick={() => onbegin(providerId, "device_code")}>Use device code</button>
        <button type="button" class="btn small quiet secondary" disabled={!saved} onclick={() => oncheck(providerId)}>Check now</button>
      </div>
      {#if !saved}<small class="setting-note">Sign-in opens once this provider has been saved, which takes a moment.</small>{/if}
      {#if deviceCode}
        <div class="device-code-instruction">
          <span>Enter this code on the page that opened in your browser:</span>
          <div class="opt-row">
            <label><span class="sr-only">Device code</span><input class="input mono device-code" readonly value={deviceCode.code} /></label>
            <button type="button" class="btn small secondary" onclick={oncopy}>Copy code</button>
            <a href={deviceCode.verificationUrl} target="_blank" rel="noreferrer">Open the page again</a>
          </div>
        </div>
      {/if}
    {/if}
  </div>
</div>

<style>
  .signed-in,
  .opt-row {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: var(--space-2);
  }

  .device-code-instruction {
    display: grid;
    gap: var(--space-2);
    font-size: var(--font-body-sm);
  }

  .device-code {
    width: 12rem;
    letter-spacing: 0.12em;
  }
</style>
