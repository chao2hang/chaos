<script lang="ts">
	import { ArrowDown, ArrowUp, Plus, Trash2 } from '@lucide/svelte';
	import { t } from '$lib/i18n.svelte';
	import type { DnsHostDto } from '$lib/api';
	import Button from '$lib/components/ui/Button.svelte';

	let {
		hosts = $bindable(),
		busy = false,
		onchange
	}: {
		hosts: DnsHostDto[];
		busy?: boolean;
		onchange?: () => void;
	} = $props();

	function emit(next: DnsHostDto[]) {
		hosts = next;
		onchange?.();
	}

	function update(index: number, patch: Partial<DnsHostDto>) {
		emit(hosts.map((host, hostIndex) => (hostIndex === index ? { ...host, ...patch } : host)));
	}

	function add() {
		emit([...hosts, { pattern: '', ip: '', ttl: 60, enabled: true }]);
	}

	function remove(index: number) {
		emit(hosts.filter((_, hostIndex) => hostIndex !== index));
	}

	function move(index: number, direction: -1 | 1) {
		const target = index + direction;
		if (target < 0 || target >= hosts.length) return;
		const next = [...hosts];
		[next[index], next[target]] = [next[target], next[index]];
		emit(next);
	}
</script>

<div class="host-list">
	{#each hosts as host, index (index)}
		<div class="host-row" class:disabled={!host.enabled}>
			<span class="index">{String(index + 1).padStart(2, '0')}</span>
			<label class="toggle">
				<input
					type="checkbox"
					checked={host.enabled}
					disabled={busy}
					aria-label={t('common.enabled')}
					onchange={(event) =>
						update(index, { enabled: (event.currentTarget as HTMLInputElement).checked })}
				/>
			</label>
			<label>
				<span>{t('dns.hostPattern')}</span>
				<input
					type="text"
					value={host.pattern}
					class:invalid={host.enabled && !host.pattern.trim()}
					placeholder="*.home.lan"
					disabled={busy}
					oninput={(event) =>
						update(index, { pattern: (event.currentTarget as HTMLInputElement).value })}
				/>
			</label>
			<label class="ip-field">
				<span>{t('dns.hostIp')}</span>
				<input
					type="text"
					value={host.ip}
					class:invalid={host.enabled && !host.ip.trim()}
					placeholder="192.168.1.10"
					disabled={busy}
					oninput={(event) =>
						update(index, { ip: (event.currentTarget as HTMLInputElement).value })}
				/>
			</label>
			<label class="ttl-field">
				<span>{t('dns.hostTtl')}</span>
				<input
					type="number"
					min="1"
					max="86400"
					value={host.ttl}
					disabled={busy}
					oninput={(event) => {
						const parsed = Number.parseInt((event.currentTarget as HTMLInputElement).value, 10);
						update(index, { ttl: Number.isFinite(parsed) && parsed > 0 ? parsed : 60 });
					}}
				/>
			</label>
			<div class="host-actions">
				<Button
					variant="ghost"
					size="icon"
					icon={ArrowUp}
					disabled={busy || index === 0}
					aria-label={t('flow.moveUp')}
					title={t('flow.moveUp')}
					onclick={() => move(index, -1)}
				/>
				<Button
					variant="ghost"
					size="icon"
					icon={ArrowDown}
					disabled={busy || index === hosts.length - 1}
					aria-label={t('flow.moveDown')}
					title={t('flow.moveDown')}
					onclick={() => move(index, 1)}
				/>
				<Button
					variant="ghost"
					size="icon"
					icon={Trash2}
					disabled={busy}
					aria-label={t('common.delete')}
					title={t('common.delete')}
					onclick={() => remove(index)}
				/>
			</div>
		</div>
	{/each}
</div>

<div class="add-row">
	<Button icon={Plus} disabled={busy} onclick={add}>{t('dns.addHost')}</Button>
</div>

<style>
	.host-list {
		display: flex;
		flex-direction: column;
		gap: var(--space-3);
	}

	.host-row {
		display: grid;
		grid-template-columns: 2rem auto minmax(10rem, 1.1fr) minmax(10rem, 1fr) 5.5rem auto;
		align-items: end;
		gap: var(--space-3);
		padding: var(--space-3);
		border: 1px solid var(--line);
		border-radius: var(--radius-md);
	}

	.host-row.disabled {
		opacity: 0.6;
	}

	.index {
		align-self: center;
		color: var(--ink-faint);
		font-family: var(--font-mono);
		font-size: 0.68rem;
	}

	.toggle {
		align-self: center;
		display: flex;
		align-items: center;
	}

	label {
		display: flex;
		min-width: 0;
		flex-direction: column;
		gap: 0.32rem;
	}

	label > span {
		color: var(--ink-muted);
		font-size: 0.68rem;
		font-weight: 650;
	}

	.ip-field input,
	.ttl-field input {
		font-family: var(--font-mono);
		font-size: 0.76rem;
	}

	.invalid {
		border-color: var(--ink);
		background: var(--danger-surface);
	}

	.host-actions {
		display: flex;
		align-items: center;
		gap: var(--space-1);
	}

	.add-row {
		padding-top: var(--space-3);
	}

	@media (max-width: 820px) {
		.host-row {
			grid-template-columns: 2rem auto minmax(0, 1fr);
		}

		.host-row label:not(.toggle),
		.host-actions {
			grid-column: 3;
		}

		.index,
		.toggle {
			grid-row: 1 / span 4;
			align-self: start;
			padding-top: var(--space-2);
		}

		.host-actions {
			justify-content: flex-end;
		}
	}
</style>
