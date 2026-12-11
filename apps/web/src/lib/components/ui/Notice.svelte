<script lang="ts">
	import { Check, CircleAlert, Info, X } from '@lucide/svelte';
	import { t } from '$lib/i18n.svelte';

	let {
		message,
		tone = 'info',
		ondismiss
	} = $props<{
		message: string;
		tone?: 'info' | 'success' | 'error';
		ondismiss?: () => void;
	}>();

	const Icon = $derived(tone === 'success' ? Check : tone === 'error' ? CircleAlert : Info);
</script>

<div class="notice {tone}" role={tone === 'error' ? 'alert' : 'status'}>
	<Icon size={16} strokeWidth={1.9} aria-hidden="true" />
	<p>{message}</p>
	{#if ondismiss}
		<button type="button" aria-label={t('common.dismiss')} title={t('common.dismiss')} onclick={ondismiss}>
			<X size={15} strokeWidth={1.8} aria-hidden="true" />
		</button>
	{/if}
</div>

<style>
	.notice {
		display: grid;
		grid-template-columns: auto 1fr auto;
		align-items: start;
		gap: var(--space-2);
		padding: 0.7rem 0.8rem;
		border: 1px solid var(--line);
		border-radius: var(--radius-md);
		background: var(--surface-subtle);
		color: var(--ink);
		font-size: 0.82rem;
		box-shadow: var(--highlight-top);
	}

	.notice :global(svg) {
		flex: 0 0 auto;
		margin-top: 0.1rem;
		color: var(--ink-faint);
	}

	.success {
		border-color: color-mix(in srgb, var(--ok) 38%, var(--line));
		background: color-mix(in srgb, var(--ok) 8%, var(--surface));
	}

	.success :global(svg) {
		color: var(--ok);
	}

	.error {
		border-color: color-mix(in srgb, var(--bad) 38%, var(--line));
		background: var(--danger-surface);
	}

	.error :global(svg) {
		color: var(--bad);
	}

	p {
		margin: 0;
		white-space: pre-wrap;
		word-break: break-word;
	}

	button {
		display: inline-grid;
		place-items: center;
		width: 1.5rem;
		height: 1.5rem;
		margin: -0.2rem -0.25rem -0.2rem 0;
		padding: 0;
		border: 0;
		border-radius: var(--radius-sm);
		background: transparent;
		color: var(--ink-muted);
	}

	button:hover {
		background: var(--surface-hover);
		color: var(--ink);
	}
</style>
