<!--
  The sign-in of a provider whose program the person signs in to at a
  terminal. This row says where it stands and what to run; the program keeps
  the sign-in to itself.
-->
<script lang="ts">
  import type { InstalledProgram } from "../../installed-programs";
  import type { ProviderSignInState } from "../../protocol/ProviderSignInState";

  interface Props {
    providerId: string;
    program: InstalledProgram;
    /** The command the provider starts its program with, where it names one. */
    command: string | null | undefined;
    saved: boolean;
    state: ProviderSignInState | undefined;
    oncheck: (id: string) => void;
  }

  let { providerId, program, command, saved, state, oncheck }: Props = $props();
  const signInCommand = $derived(`${command?.trim() || program.command} ${program.signInArguments}`);
</script>

<div class="setting">
  <div class="setting-text">{program.account}<small>This provider uses the sign-in its program holds in place of a key. Swage asks the program whether you are signed in and reads nothing else of it.</small></div>
  <div class="setting-control stack">
    {#if state?.status === "not_on_plan"}
      <p class="sign-in-guidance">The program is signed in, but not on a subscription, so its turns would be billed another way and Swage runs none in it. To use your subscription, run <code>{signInCommand}</code> in a terminal on the computer Swage runs on, then check again.</p>
    {:else if state?.status !== "signed_in"}
      <p class="sign-in-guidance">To sign in, run <code>{signInCommand}</code> in a terminal on the computer Swage runs on, then check again.</p>
      {#if !saved}<small class="setting-note">The sign-in can be checked once this provider has been saved, which takes a moment.</small>{/if}
    {/if}
    <div class="opt-row">
      {#if state?.status === "signed_in"}
        <span class="credential-status set">Signed in{state.account?.email ? ` as ${state.account.email}` : ""}</span>
      {/if}
      <button type="button" class="btn small secondary" disabled={!saved} onclick={() => oncheck(providerId)}>Check now</button>
    </div>
  </div>
</div>

<style>
  .opt-row {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: var(--space-2);
  }
</style>
