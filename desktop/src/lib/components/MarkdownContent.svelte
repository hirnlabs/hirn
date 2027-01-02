<script lang="ts">
  import { cn } from '$lib/utils';
  import { renderMarkdown } from '../utils/markdown';

  let { content, class: className = '' }: { content: string; class?: string } = $props();

  let html = $derived(renderMarkdown(content));
</script>

<div class={cn('hirn-markdown prose prose-sm dark:prose-invert max-w-none select-text break-words', className)}>
  {@html html}
</div>
