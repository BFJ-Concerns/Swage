<!--
  Signing a Codex provider in to a ChatGPT account. Codex holds the sign-in
  and refreshes it; this row starts it, shows where it stands and what its
  turns are billed to, and ends it.
-->
<script module lang="ts">
  /** What the person enters on the page a device sign-in opens. */
  export interface DeviceCode {
    code: string;
    verificationUrl: string;
  }
</script>

<script lang="ts">
  import { turnsBilledTo, type InstalledProgram } from "../../installed-programs";
  import type { ProviderSignInState } from "../../protocol/ProviderSignInState";
  import type { SignInMethod } from "../../protocol/SignInMethod";

  interface Props {
    providerId: string;
    program: InstalledProgram;
    saved: boolean;
    state: ProviderSignInState | undefined;
    /** The sign-in in hand, where one is waiting on the person. */
    attempt: { deviceCode: DeviceCode | null } | undefined;
    error: string | undefined;
    onbegin: (id: string, method: SignInMethod) => void;
    oncheck: (id: string) => void;
    oncopy: (id: string) => void;
    onend: (id: string) => void;
  }

  let { providerId, program, saved, state, attempt, error, onbegin, oncheck, oncopy, onend }: Props = $props();
  const deviceCode = $derived(attempt?.deviceCode);
</script>

<div class="setting">
  <div class="setting-text">{program.account}<small>This provider uses a ChatGPT sign-in in place of a key. Codex keeps the sign-in fresh.</small></div>
  <div class="setting-control stack">
    {#if state?.status === "signed_in"}
      <div class="signed-in">
        <span class="credential-status set">Signed in{state.account?.email ? ` as ${state.account.email}` : ""}</span>
        <button type="button" class="btn small secondary" onclick={() => onend(providerId)}>Sign out</button>
        <button type="button" class="btn small quiet secondary" onclick={() => oncheck(providerId)}>Check now</button>
      </div>
      {#if state.account}<p class="setting-note">{turnsBilledTo(program, state.account)}</p>{/if}
    {:else}
      {#if attempt}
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
            <button type="button" class="btn small secondary" onclick={() => oncopy(providerId)}>Copy code</button>
            <a href={deviceCode.verificationUrl} target="_blank" rel="noreferrer">Open the page again</a>
          </div>
        </div>
      {/if}
    {/if}
    {#if error}<p class="setting-error" role="alert">{error}</p>{/if}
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
