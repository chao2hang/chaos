<script lang="ts">
	import type { Snippet } from 'svelte';
	import AppLogo from './AppLogo.svelte';
	import LocaleSwitcher from '$lib/LocaleSwitcher.svelte';

	let { title, description, children } = $props<{
		title: string;
		description: string;
		children: Snippet;
	}>();
</script>

<div class="auth-shell">
	<header>
		<a href="/" aria-label="chaos"><AppLogo /></a>
		<div class="language"><LocaleSwitcher /></div>
	</header>
	<main>
		<section class="auth-content">
			<h1>{title}</h1>
			<p class="description">{description}</p>
			<div class="auth-body">{@render children()}</div>
		</section>
	</main>
</div>

<style>
	.auth-shell {
		position: relative;
		display: grid;
		grid-template-rows: auto 1fr;
		/* Document overflow is hidden globally; this shell owns auth-page scrolling. */
		height: 100%;
		min-height: 100%;
		overflow-y: auto;
		background: var(--ambient);
	}

	.auth-shell::before {
		content: '';
		position: absolute;
		top: -10rem;
		right: -6rem;
		width: 34rem;
		height: 20rem;
		transform: rotate(-38deg);
		background: linear-gradient(90deg, transparent, var(--ambient-streak), transparent);
		filter: blur(42px);
		pointer-events: none;
	}

	header {
		position: relative;
		z-index: 1;
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: var(--space-4);
		min-height: 4.5rem;
		padding: 0 var(--space-8);
	}

	header a {
		text-decoration: none;
	}

	.language {
		width: 8.5rem;
	}

	main {
		position: relative;
		z-index: 1;
		display: grid;
		place-items: center;
		padding: var(--space-10) var(--space-4);
	}

	.auth-content {
		width: min(24rem, 100%);
		padding: var(--space-6);
		border: 1px solid var(--window-stroke);
		border-radius: var(--radius-window);
		background: var(--surface);
		box-shadow: var(--shadow-float), var(--highlight-top);
	}

	h1 {
		margin: 0;
		font-size: 1.5rem;
		font-weight: 700;
		line-height: 1.2;
		letter-spacing: -0.02em;
	}

	.description {
		margin: var(--space-2) 0 0;
		color: var(--ink-muted);
		font-size: 0.86rem;
	}

	.auth-body {
		margin-top: var(--space-8);
	}

	@media (max-width: 640px) {
		header {
			min-height: 4rem;
			padding: 0 var(--space-4);
		}

		main {
			place-items: start center;
			padding-top: var(--space-12);
		}
	}
</style>
