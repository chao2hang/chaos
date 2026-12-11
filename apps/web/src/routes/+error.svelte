<script lang="ts">
	import { page } from '$app/state';
	import ActionLink from '$lib/components/ui/ActionLink.svelte';
	import AppLogo from '$lib/components/ui/AppLogo.svelte';
	import Button from '$lib/components/ui/Button.svelte';
	import LocaleSwitcher from '$lib/LocaleSwitcher.svelte';
	import { initLocale, t } from '$lib/i18n.svelte';

	// Error pages render outside the (app) layout, so nothing else has run
	// initLocale yet: without this a 404 reached from a deep link is always
	// English even for a zh-CN operator.
	$effect(() => {
		initLocale();
	});

	const status = $derived(page.status);
	const message = $derived(
		status === 404 ? t('error.pageNotFound') : page.error?.message || t('error.unknown')
	);
</script>

<svelte:head>
	<title>{status} · chaos</title>
</svelte:head>

<div class="error-shell">
	<header>
		<a href="/" aria-label="chaos"><AppLogo /></a>
		<div class="language"><LocaleSwitcher /></div>
	</header>
	<main>
		<section>
			<p class="status" aria-hidden="true">{status}</p>
			<h1>{message}</h1>
			<div class="actions">
				<ActionLink href="/dashboard" variant="primary">{t('nav.dashboard')}</ActionLink>
				<Button variant="ghost" onclick={() => location.reload()}>{t('common.reload')}</Button>
			</div>
		</section>
	</main>
</div>

<style>
	.error-shell {
		display: grid;
		grid-template-rows: auto 1fr;
		height: 100%;
		min-height: 100%;
		overflow-y: auto;
		background: var(--canvas);
	}

	header {
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: var(--space-4);
		padding: var(--space-4) var(--space-5);
		border-bottom: 1px solid var(--line);
	}

	.language {
		width: 10rem;
	}

	main {
		display: grid;
		place-items: center;
		padding: var(--space-6);
	}

	section {
		display: flex;
		max-width: 32rem;
		flex-direction: column;
		gap: var(--space-3);
		text-align: center;
	}

	.status {
		margin: 0;
		color: var(--ink-faint);
		font-family: var(--font-mono);
		font-size: 0.75rem;
		letter-spacing: 0.14em;
	}

	h1 {
		margin: 0;
		font-size: 1.35rem;
		line-height: 1.3;
	}

	.actions {
		display: flex;
		gap: var(--space-2);
		justify-content: center;
		padding-top: var(--space-2);
	}
</style>
