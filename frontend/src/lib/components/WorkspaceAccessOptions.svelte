<script lang="ts">
  interface Props {
    canWrite: boolean;
    disabled?: boolean;
  }

  let { canWrite = $bindable(), disabled = false }: Props = $props();
</script>

<label class="check"><input type="checkbox" bind:checked={canWrite} {disabled} /> Agents may change files in it</label>
