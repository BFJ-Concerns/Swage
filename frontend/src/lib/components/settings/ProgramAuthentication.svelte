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
  <div class="setting-text">{program.account}<small>Uses {program.name}'s own sign-in instead of an API key. Swage checks your sign-in status{#if program.mayUseOwnSetup && ownSetup}{" "}and reads the {program.name} settings described below.{:else}{" "}and available models, and reads nothing else from {program.name}.{/if}</small></div>
  <div class="setting-control stack">
    {#if state?.status === "not_on_plan"}
      <p class="sign-in-guidance">{program.name} is signed in, but not with your {program.account}, so Swage will not run turns until this is resolved.{worksOn}{#if program.mayUseOwnSetup && startedBy}{" "}Swage starts it with <code>{startedBy}</code>; if that overrides your account, clear “{commandLabel}” below and check again.{/if} To use your {program.account}, run <code>{signInCommand}</code> in a terminal on the gateway machine, then check again.{#if program.mayUseOwnSetup}{" "}To use its current setup instead, turn on “{ownSetupLabel}”.{/if}</p>
    {:else if state?.status !== "signed_in"}
      <p class="sign-in-guidance">Run <code>{signInCommand}</code> in a terminal on the gateway machine, then choose Check now.</p>
      {#if !saved}<small class="setting-note">Sign-in can be checked once this provider finishes saving.</small>{/if}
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
      <small id={`provider-${providerId}-own-setup-help`}>Enable if {program.name} uses a gateway or API key instead of a subscription. Turns then use and are billed to that setup. Swage passes your {program.name} auth commands, model choices, and environment variables (such as API URLs or keys), excluding session-behaviour overrides, hooks, plugins, permissions, and instructions. When off, turns run only on your subscription.</small>
    </div>
    <div class="setting-control">
      <input id={`provider-${providerId}-own-setup`} type="checkbox" aria-describedby={`provider-${providerId}-own-setup-help`} bind:checked={ownSetup} />
    </div>
  </div>
  <div class="setting">
    <div class="setting-text">
      <label for={`provider-${providerId}-command`}>{commandLabel}</label>
      <small id={`provider-${providerId}-command-help`}>Executable Swage runs for {program.name} (applies whether “{ownSetupLabel}” is on or off). Leave empty to run {program.command}. Swage does not load shell aliases or profiles; if you rely on them for environment setup, wrap {program.name} in a script and enter its full path here.</small>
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
