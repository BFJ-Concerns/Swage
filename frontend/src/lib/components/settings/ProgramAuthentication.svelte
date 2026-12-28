<!--
  The sign-in of a provider whose program the person signs in to at a
  terminal. This row says where it stands, what its turns are billed to and
  what to run; the program keeps the sign-in to itself. A program that may be
  set up to work on something other than the person's plan is given that here,
  and only here.
-->
<script lang="ts">
  import { turnsBilledTo, type InstalledProgram } from "../../installed-programs";
  import { settingsLabels } from "../../protocol/settings-labels";
  import type { ProviderSignInState } from "../../protocol/ProviderSignInState";

  interface Props {
    providerId: string;
    program: InstalledProgram;
    /** The command the provider starts its program with, where it names one. */
    command: string | null | undefined;
    /** Whether the program may work on whatever it is set up with. */
    ownSetup: boolean;
    saved: boolean;
    state: ProviderSignInState | undefined;
    error: string | undefined;
    oncheck: (id: string) => void;
  }

  let { providerId, program, command = $bindable(), ownSetup = $bindable(), saved, state, error, oncheck }: Props = $props();
  const signInCommand = $derived(`${command?.trim() || program.command} ${program.signInArguments}`);
  const ownSetupLabel = settingsLabels["providers.*.program_setup"];
  const commandLabel = settingsLabels["providers.*.command"];
  /** What the person has Swage start in place of the program itself. */
  const startedBy = $derived(command?.trim() && command.trim() !== program.command ? command.trim() : null);
  const worksOn = $derived(state?.account?.named ? ` It is set up with ${state.account.named}.` : "");
</script>

<div class="setting">
  <div class="setting-text">{program.account}<small>This provider uses the sign-in its program holds in place of a key. Swage asks the program whether you are signed in{#if program.mayUseOwnSetup && ownSetup}. It also reads the part of your {program.name} settings described below, which can hold an address or a key.{:else} and which models it offers, and reads nothing else of it.{/if}</small></div>
  <div class="setting-control stack">
    {#if state?.status === "not_on_plan"}
      <p class="sign-in-guidance">{program.name} is signed in, but not with your {program.account}, so its turns would be billed another way and Swage runs none in it.{worksOn}{#if program.mayUseOwnSetup && startedBy} Swage starts it with <code>{startedBy}</code>, which may be what sets it up that way. If so, empty “{commandLabel}” below and check again.{/if} To use that account, run <code>{signInCommand}</code> in a terminal on the computer Swage runs on, then check again.{#if program.mayUseOwnSetup} To run turns on what it is set up with, turn on “{ownSetupLabel}”.{/if}</p>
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
    {#if state?.status === "signed_in" && state.account}<p class="setting-note">{turnsBilledTo(program, state.account)}</p>{/if}
    {#if error}<p class="setting-error" role="alert">{error}</p>{/if}
  </div>
</div>
{#if program.mayUseOwnSetup}
  <div class="setting">
    <div class="setting-text">
      <label for={`provider-${providerId}-own-setup`}>{ownSetupLabel}</label>
      <small id={`provider-${providerId}-own-setup-help`}>Turn this on if your {program.name} goes through a gateway or uses an API key. Turns then run on whatever it is set up with and are billed there. Each time Swage starts it, it hands over part of your {program.name} settings: the commands that sign it in, which {program.name} then runs, your choice of models, and the variables they set, such as an address or key, except those that would change how it works in a session. Your hooks, plugins, permissions and instructions stay out. While it is off, turns run on your subscription or not at all.</small>
    </div>
    <div class="setting-control">
      <input id={`provider-${providerId}-own-setup`} type="checkbox" aria-describedby={`provider-${providerId}-own-setup-help`} bind:checked={ownSetup} />
    </div>
  </div>
  <div class="setting">
    <div class="setting-text">
      <label for={`provider-${providerId}-command`}>{commandLabel}</label>
      <small id={`provider-${providerId}-command-help`}>What Swage starts for {program.name}, whether “{ownSetupLabel}” is on or off. Leave it empty to start {program.name} itself. Swage does not read shell aliases or profiles, so if yours gives {program.name} its address or key, put that in a script that starts it and enter the script's full path here.</small>
    </div>
    <div class="setting-control">
      <input
        id={`provider-${providerId}-command`}
        type="text"
        class="input mono"
        aria-describedby={`provider-${providerId}-command-help`}
        value={command ?? ""}
        onchange={(event) => command = event.currentTarget.value.trim() || null}
        placeholder={program.command}
        autocomplete="off"
      />
    </div>
  </div>
{/if}

<style>
  .opt-row {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: var(--space-2);
  }
</style>
