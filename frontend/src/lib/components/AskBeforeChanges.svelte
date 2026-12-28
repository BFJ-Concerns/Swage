<!--
  Whether what an agent would change waits for a yes, chosen beside the way
  it runs and whichever that is. The box shows what is in force, which the
  person's choice may not yet be.
-->
<script lang="ts">
  import { ASK_BEFORE_CHANGES, ASK_BEFORE_CHANGES_MEANING } from "../ways-of-running";

  interface Props {
    checked: boolean;
    disabled?: boolean;
    onChoose: (checked: boolean) => void;
  }

  let { checked, disabled = false, onChoose }: Props = $props();
  const uid = $props.id();
</script>

<label>
  <input
    type="checkbox"
    {checked}
    {disabled}
    aria-describedby={`${uid}-meaning`}
    onchange={(event) => {
      const box = event.currentTarget;
      const next = box.checked;
      box.checked = checked;
      onChoose(next);
    }}
  />
  <span>{ASK_BEFORE_CHANGES}<small id={`${uid}-meaning`}>{ASK_BEFORE_CHANGES_MEANING}</small></span>
</label>

<style>
  label {
    display: flex;
    align-items: baseline;
    gap: var(--space-2);
    max-width: 36rem;
    margin-top: var(--space-3);
    color: var(--ink);
    font-size: var(--font-body-sm);
    text-align: left;
  }

  small {
    display: block;
    color: var(--ink-soft);
    line-height: 1.5;
  }
</style>
