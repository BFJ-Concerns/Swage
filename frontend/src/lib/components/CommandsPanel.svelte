<script lang="ts">
  import ResolvedSkillsPanel from "./ResolvedSkillsPanel.svelte";

  interface Props {
    topicId: string | null;
    generalName?: string;
  }

  let { topicId, generalName = "General" }: Props = $props();
</script>

<ResolvedSkillsPanel {topicId} {generalName} presentation="commands" />
