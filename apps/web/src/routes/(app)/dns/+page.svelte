<script lang="ts">
	import { onMount } from 'svelte';
	import { beforeNavigate } from '$app/navigation';
	import { RefreshCw, Save } from '@lucide/svelte';
import {
			getDns,
			putDns,
			ApiClientError,
			isSessionRedirectPending,
			type DnsHostDto,
			type RoutingRuleDto
		} from '$lib/api';
		import { interceptDirtyNavigation } from '$lib/dirtyNavigation.svelte';
		import { apiErrorText, t } from '$lib/i18n.svelte';
	import Button from '$lib/components/ui/Button.svelte';
	import AppPage from '$lib/components/ui/AppPage.svelte';
	import ConfirmDialog from '$lib/components/ui/ConfirmDialog.svelte';
	import Field from '$lib/components/ui/Field.svelte';
	import LoadingState from '$lib/components/ui/LoadingState.svelte';
	import PageHeader from '$lib/components/ui/PageHeader.svelte';
	import Section from '$lib/components/ui/Section.svelte';
	import DnsHostEditor from '$lib/components/features/DnsHostEditor.svelte';
	import NamedEndpointEditor, {
		type NamedEndpoint
	} from '$lib/components/features/NamedEndpointEditor.svelte';
	import RoutingRuleEditor from '$lib/components/features/RoutingRuleEditor.svelte';
	import { toast } from '$lib/toast.svelte';

	let upstreams = $state<NamedEndpoint[]>([]);
	let rules = $state<RoutingRuleDto[]>([]);
	let hosts = $state<DnsHostDto[]>([]);
	let fallback = $state('alidns');
	let loaded = $state(false);
	let busy = $state(false);
	let savedSnapshot = $state('');
	let confirmReload = $state(false);

	function snapshot() {
		return JSON.stringify({ upstreams, rules, hosts, fallback });
	}

	async function load() {
		busy = true;
		try {
			const document = await getDns();
			upstreams = document.upstreams.map((upstream) => ({
				name: upstream.name,
				value: upstream.address
			}));
			rules = document.rules.map((rule) => ({
				expression: rule.expression,
				outbound: rule.upstream,
				enabled: rule.enabled
			}));
			hosts = (document.hosts ?? []).map((host) => ({
				pattern: host.pattern,
				ip: host.ip,
				ttl: host.ttl,
				enabled: host.enabled
			}));
			fallback = document.fallback;
			savedSnapshot = snapshot();
			confirmReload = false;
		} catch (cause) {
			toast.error({
				title: cause instanceof ApiClientError ? apiErrorText(cause) : t('dns.loadFailed')
			});
		} finally {
			busy = false;
			loaded = true;
		}
	}

	onMount(() => {
		void load();
	});

beforeNavigate(({ cancel, to }) => {
			if (!dirty || typeof window === 'undefined') return;
			if (isSessionRedirectPending()) return;
			interceptDirtyNavigation({
				dirty: true,
				cancel,
				href: to?.url.href ?? null
			});
		});

	$effect(() => {
		if (typeof document === 'undefined') return;
		document.documentElement.dataset.chaosUnsaved = dirty ? 'true' : 'false';
		return () => {
			delete document.documentElement.dataset.chaosUnsaved;
		};
	});

	function requestReload() {
		if (dirty) confirmReload = true;
		else void load();
	}

	async function onSave() {
		const names = upstreams.map((upstream) => upstream.name.trim()).filter(Boolean);
		const nameSet = new Set(names);
		if (!upstreams.length || upstreams.some((upstream) => !upstream.name.trim() || !upstream.value.trim())) {
			toast.error({ title: t('dns.upstreamRequired') });
			return;
		}
		if (nameSet.size !== names.length) {
			toast.error({ title: t('dns.duplicateUpstream') });
			return;
		}
		if (!fallback.trim() || !nameSet.has(fallback.trim())) {
			toast.error({ title: t('dns.invalidFallback') });
			return;
		}
		if (
			rules.some(
				(rule) =>
					rule.enabled &&
					(!rule.expression.trim() || !rule.outbound.trim() || !nameSet.has(rule.outbound.trim()))
			)
		) {
			toast.error({ title: t('dns.invalidRule') });
			return;
		}
		if (hosts.some((host) => host.enabled && (!host.pattern.trim() || !host.ip.trim()))) {
			toast.error({ title: t('dns.invalidHost') });
			return;
		}

		busy = true;
		try {
			const document = await putDns({
				upstreams: upstreams.map((upstream) => ({
					name: upstream.name.trim(),
					address: upstream.value.trim()
				})),
				rules: rules.map((rule) => ({
					expression: rule.expression.trim(),
					upstream: rule.outbound.trim(),
					enabled: rule.enabled
				})),
				hosts: hosts.map((host) => ({
					pattern: host.pattern.trim(),
					ip: host.ip.trim(),
					ttl: host.ttl > 0 ? Math.min(host.ttl, 86400) : 60,
					enabled: host.enabled
				})),
				fallback: fallback.trim()
			});
			upstreams = document.upstreams.map((upstream) => ({ name: upstream.name, value: upstream.address }));
			rules = document.rules.map((rule) => ({
				expression: rule.expression,
				outbound: rule.upstream,
				enabled: rule.enabled
			}));
			hosts = (document.hosts ?? []).map((host) => ({
				pattern: host.pattern,
				ip: host.ip,
				ttl: host.ttl,
				enabled: host.enabled
			}));
			fallback = document.fallback;
savedSnapshot = snapshot();
				toast.success({
					title: t('dns.saved'),
					description: t('dns.applyHint')
				});
			} catch (cause) {
				toast.error({
					title: cause instanceof ApiClientError ? apiErrorText(cause) : t('dns.saveFailed')
				});
			} finally {
				busy = false;
			}
		}

	function onBeforeUnload(event: BeforeUnloadEvent) {
		if (!dirty || isSessionRedirectPending()) return;
		event.preventDefault();
		event.returnValue = '';
	}

	const upstreamNames = $derived(upstreams.map((upstream) => upstream.name.trim()).filter(Boolean));
	const dirty = $derived(loaded && snapshot() !== savedSnapshot);
</script>

<svelte:window onbeforeunload={onBeforeUnload} />

<AppPage>
	<PageHeader title={t('dns.title')} description={t('dns.subtitle')} meta="network / dns">
		{#snippet actions()}
			<Button
				variant="ghost"
				size="icon"
				icon={RefreshCw}
				disabled={busy}
				aria-label={t('common.reload')}
				title={t('common.reload')}
				onclick={requestReload}
			/>
			<Button variant="primary" icon={Save} loading={busy && loaded} disabled={!dirty} onclick={onSave}>
				{busy && loaded ? t('common.saving') : t('common.saveChanges')}
			</Button>
		{/snippet}
</PageHeader>

		{#if !loaded}
		<LoadingState label={t('common.loading')} />
	{:else}
		<Section title={t('dns.upstreams')} description={t('dns.upstreamsDescription')} count={upstreams.length}>
			<NamedEndpointEditor
				bind:items={upstreams}
				nameLabel={t('dns.name')}
				valueLabel={t('dns.address')}
				namePlaceholder="alidns"
				valuePlaceholder="https://dns.alidns.com/dns-query"
				addLabel={t('dns.addUpstream')}
				{busy}
			/>
		</Section>

		<Section title={t('dns.defaultsTitle')} description={t('dns.hint')}>
			<div class="fallback-field">
				<Field label={t('dns.fallback')} forId="dns-fallback">
					<select id="dns-fallback" bind:value={fallback} disabled={busy}>
						{#if fallback && !upstreamNames.includes(fallback)}<option value={fallback}>{fallback}</option>{/if}
						{#each upstreamNames as name (name)}<option value={name}>{name}</option>{/each}
					</select>
				</Field>
			</div>
		</Section>

		<Section title={t('dns.hosts')} description={t('dns.hostsDescription')} count={hosts.length}>
			<DnsHostEditor bind:hosts {busy} />
		</Section>

		<Section title={t('dns.rules')} description={t('dns.rulesDescription')} count={rules.length}>
			<RoutingRuleEditor bind:rules outbounds={upstreamNames} {busy} />
		</Section>

		{#if dirty}
			<div class="sticky-actions">
				<div class="sticky-actions__copy">
					<strong>{t('common.unsavedChanges')}</strong>
					<span>{t('dns.unsavedDescription')}</span>
				</div>
				<div class="inline-actions">
					<Button disabled={busy} onclick={requestReload}>{t('common.discard')}</Button>
					<Button variant="primary" icon={Save} loading={busy} onclick={onSave}>{t('common.saveChanges')}</Button>
				</div>
			</div>
		{/if}
	{/if}
</AppPage>

<ConfirmDialog
	bind:open={confirmReload}
	title={t('common.discardTitle')}
	description={t('common.discardDescription')}
	confirmLabel={t('common.discard')}
	cancelLabel={t('common.cancel')}
	danger
	onconfirm={load}
/>

<style>
	.fallback-field {
		width: min(22rem, 100%);
	}

</style>
