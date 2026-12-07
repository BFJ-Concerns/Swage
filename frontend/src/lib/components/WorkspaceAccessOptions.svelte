<script lang="ts">
  interface Props {
    canWrite: boolean;
    disabled?: boolean;
  }

  let { canWrite = $bindable(), disabled = false }: Props = $props();
</script>

<div class="workspace-options">
  <label><input type="checkbox" bind:checked={canWrite} {disabled} /> Allow file changes</label>
</div>

<style>
  .workspace-options { display: flex; flex-wrap: wrap; gap: 12px; }
  label { display: flex; align-items: center; gap: 6px; font-size: 13px; }
</style>
