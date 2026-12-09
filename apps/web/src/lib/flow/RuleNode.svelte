<script lang="ts">
	import { Handle, Position, type NodeProps } from '@xyflow/svelte';
	import type { OrchestrationRuleData, OrchestrationRuleMatcher } from '$lib/api';
	import { GEOIP_OPTIONS, GEOSITE_OPTIONS, parseGeoCodes } from '$lib/geoOptions';
	import { t } from '$lib/i18n.svelte';

	let { data, selected = false }: NodeProps = $props();
	const details = $derived(data as unknown as OrchestrationRuleData);
	const matchers = $derived(details.matchers ?? []);

	function kindLabel(kind: OrchestrationRuleMatcher['kind'] | undefined): string {
		switch (kind) {
			case 'domain_suffix':
				return t('flow.matcher.domainSuffix');
			case 'domain_full':
				return t('flow.matcher.domainFull');
			case 'domain_keyword':
				return t('flow.matcher.domainKeyword');
			case 'destination_cidr':
				return t('flow.matcher.destinationCidr');
			case 'source_cidr':
				return t('flow.matcher.sourceCidr');
			case 'geosite':
				return t('flow.matcher.geosite');
			case 'geoip':
				return t('flow.matcher.geoip');
			case 'source_port':
				return t('flow.matcher.sourcePort');
			case 'dest_port':
				return t('flow.matcher.destPort');
			case 'ip_version':
				return t('flow.matcher.ipVersion');
			case 'process_name':
				return t('flow.matcher.processName');
			case 'mac_address':
				return t('flow.matcher.macAddress');
			case 'protocol':
				return t('flow.matcher.protocol');
			default:
				return kind ?? '';
		}
	}

	function patternLabel(matcher: OrchestrationRuleMatcher): string {
		const pattern = matcher.pattern || t('flow.rule.emptyPattern');
		if (matcher.kind === 'geoip' || matcher.kind === 'geosite') {
			const options = matcher.kind === 'geosite' ? GEOSITE_OPTIONS : GEOIP_OPTIONS;
			const codes = parseGeoCodes(pattern);
			if (!codes.length) return t('flow.rule.emptyPattern');
			return codes
				.map((code) => {
					const option = options.find((item) => item.code === code);
					if (!option) return code;
					const label = t(option.labelKey);
					return label === option.labelKey ? code : label;
				})
				.join(' · ');
		}
		if (
			matcher.kind === 'domain_suffix' ||
			matcher.kind === 'domain_full' ||
			matcher.kind === 'domain_keyword'
		) {
			const parts = pattern
				.split(/[\s,;]+/)
				.map((part) => part.trim().toLowerCase().replace(/^\.+|\.+$/g, ''))
				.filter(Boolean);
			if (!parts.length) return t('flow.rule.emptyPattern');
			if (parts.length === 1) return parts[0];
			return `${parts[0]} · +${parts.length - 1}`;
		}
		return pattern;
	}

	const visibleMatchers = $derived(matchers.slice(0, 2));
	const hiddenCount = $derived(Math.max(0, matchers.length - 2));
	const headerLabel = $derived(
		matchers.length > 1
			? details.combinator === 'all'
				? t('flow.rule.allOf')
				: t('flow.rule.anyOf')
			: kindLabel(matchers[0]?.kind)
	);
</script>

<div class="rule-node" class:selected>
	<Handle type="target" position={Position.Left} id="in" />
	<header>
		<span>{headerLabel}</span>
		<small>#{details.priority ?? '?'}</small>
	</header>
	<div class="matcher-lines">
		{#if visibleMatchers.length}
			{#each visibleMatchers as matcher, index (index)}
				<div class="matcher-line">
					<span>{kindLabel(matcher.kind)}</span>
					<strong title={matcher.pattern || ''}>{patternLabel(matcher)}</strong>
				</div>
			{/each}
			{#if hiddenCount}
				<small class="more">{t('flow.rule.moreMatchers', { count: hiddenCount })}</small>
			{/if}
		{:else}
			<strong>{t('flow.rule.emptyPattern')}</strong>
		{/if}
	</div>
	<span class="target">{t('flow.rule.to')} {details.target_name || t('flow.rule.connectTarget')}</span>
	<Handle type="source" position={Position.Right} id="out" />
</div>

<style>
	.rule-node {
		width: 14.5rem;
		min-height: 5.65rem;
		padding: 0.65rem 0.75rem;
		border: 1px solid var(--line-strong);
		border-radius: var(--radius-md);
		background: var(--surface);
		color: var(--ink);
		box-shadow: 0 0 0 0 transparent;
		transition:
			border-color 120ms ease,
			box-shadow 120ms ease;
	}

	.rule-node:hover,
	.rule-node.selected {
		border-color: var(--ink);
	}

.rule-node.selected {
			box-shadow: 0 0 0 3px var(--selection-ring);
		}

	header {
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: var(--space-2);
		padding-bottom: 0.4rem;
		border-bottom: 1px solid var(--line);
	}

	header span,
	header small,
	.target {
		color: var(--ink-muted);
		font-family: var(--font-mono);
		font-size: 0.56rem;
		font-weight: 700;
	}

	.matcher-lines {
		display: flex;
		flex-direction: column;
		gap: 0.3rem;
		margin-top: 0.5rem;
	}

	.matcher-line {
		display: flex;
		align-items: baseline;
		gap: 0.35rem;
		min-width: 0;
	}

	.matcher-line > span {
		flex: none;
		color: var(--ink-muted);
		font-family: var(--font-mono);
		font-size: 0.52rem;
		text-transform: uppercase;
		letter-spacing: 0.04em;
	}

	.matcher-line > strong {
		min-width: 0;
		margin-top: 0;
	}

	.more {
		color: var(--ink-muted);
		font-family: var(--font-mono);
		font-size: 0.54rem;
	}

	strong,
	.target {
		display: block;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}

	strong {
		font-family: var(--font-mono);
		font-size: 0.72rem;
		font-weight: 680;
	}

	.target {
		margin-top: 0.38rem;
		font-weight: 500;
	}

	.rule-node :global(.svelte-flow__handle) {
		width: 0.6rem;
		height: 0.6rem;
		border: 2px solid var(--surface);
		background: var(--ink);
	}
</style>
