<script lang="ts">
	import type { Snippet } from 'svelte';

	let {
		title,
		description,
		meta,
		actions
	} = $props<{
		title: string;
		description?: string;
		meta?: string;
		actions?: Snippet;
	}>();
</script>

<!-- Every route rendered the same `<title>chaos</title>`, so tabs, history and
     bookmarks were indistinguishable and a background tab gave no hint of what
     it was. PageHeader is on all ten app pages, which makes it the one place
     that knows the current screen's name. -->
<svelte:head>
	<title>{title ? `${title} · chaos` : 'chaos'}</title>
</svelte:head>

<header class="page-header">
	<div class="copy">
		{#if meta}<p class="meta">{meta}</p>{/if}
		<h1>{title}</h1>
		{#if description}<p class="description">{description}</p>{/if}
	</div>
	{#if actions}<div class="header-actions">{@render actions()}</div>{/if}
</header>

<style>
	.page-header {
		display: flex;
		align-items: flex-end;
		justify-content: space-between;
		flex-shrink: 0;
		gap: var(--space-6);
		padding-bottom: var(--space-5);
		border-bottom: 1px solid var(--window-stroke);
	}

	.copy {
		min-width: 0;
	}

	.meta {
		margin: 0 0 var(--space-2);
		color: var(--ink-faint);
		font-family: var(--font-mono);
		font-size: 0.66rem;
		text-transform: uppercase;
	}

	h1 {
		margin: 0;
		font-size: 1.6rem;
		font-weight: 700;
		line-height: 1.12;
		letter-spacing: -0.02em;
	}

	.description {
		max-width: 44rem;
		margin: var(--space-2) 0 0;
		color: var(--ink-muted);
		font-size: 0.88rem;
	}

	.header-actions {
		display: flex;
		align-items: center;
		justify-content: flex-end;
		flex-wrap: wrap;
		gap: var(--space-2);
		flex: 0 0 auto;
	}

	@media (max-width: 640px) {
		.page-header {
			align-items: stretch;
			flex-direction: column;
			gap: var(--space-4);
		}

		.header-actions {
			justify-content: flex-start;
		}
	}
</style>
