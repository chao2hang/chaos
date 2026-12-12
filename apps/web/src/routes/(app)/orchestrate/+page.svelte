<script lang="ts">
	import { onMount } from 'svelte';
	import { beforeNavigate } from '$app/navigation';
	import { interceptDirtyNavigation } from '$lib/dirtyNavigation.svelte';
	import { page } from '$app/state';
	import type { Connection } from '@xyflow/svelte';
import {
			AlertTriangle,
			Boxes,
			Check,
			FlaskConical,
			Layers3,
			LayoutGrid,
			ListFilter,
			LockKeyhole,
			PanelLeft,
			PanelRight,
			Play,
			Plus,
			RadioTower,
			Redo2,
			RefreshCw,
			Save,
			Server,
			Undo2
		} from '@lucide/svelte';
		import {
			ApiClientError,
			getOrchestration,
			listGroups,
			listNodes,
			listSubscriptions,
			publishOrchestration,
			putOrchestration,
			isSessionRedirectPending,
			type GroupDto,
			type NodeDto,
			type OrchestrationDocument,
			type OrchestrationEdgeDto,
			type OrchestrationNodeDto,
			type OrchestrationNodeGroupData,
			type OrchestrationPlanIssue,
			type OrchestrationRuleData,
			type SubscriptionDto
		} from '$lib/api';
		import { apiErrorText, t } from '$lib/i18n.svelte';
		import {
			autoLayout,
			createGroupNode,
			createRuleNode,
			MAX_RULE_MATCHERS,
			decorateDocument,
			ORCHESTRATION_VERSION,
			parseDomainList,
			sanitizeDocument,
			serializeDomainList,
			setEndTarget,
			setRuleTarget,
			validateLocal
		} from '$lib/orchestration';
		import Button from '$lib/components/ui/Button.svelte';
		import AppPage from '$lib/components/ui/AppPage.svelte';
		import ConfirmDialog from '$lib/components/ui/ConfirmDialog.svelte';
		import EmptyState from '$lib/components/ui/EmptyState.svelte';
		import LoadingState from '$lib/components/ui/LoadingState.svelte';
		import { toast } from '$lib/toast.svelte';
		import PageHeader from '$lib/components/ui/PageHeader.svelte';
		import SegmentedControl from '$lib/components/ui/SegmentedControl.svelte';
		import OrchestrationCanvas from '$lib/components/features/OrchestrationCanvas.svelte';
		import OrchestrationInspector from '$lib/components/features/OrchestrationInspector.svelte';
		import RouteTestPanel from '$lib/components/features/RouteTestPanel.svelte';

		type AddableNodeKind = 'rule' | 'node_group';

		let flowNodes = $state.raw<OrchestrationNodeDto[]>([]);
		let flowEdges = $state.raw<OrchestrationEdgeDto[]>([]);
		let viewport = $state({ x: 0, y: 0, zoom: 0.85 });
		let inventoryNodes = $state<NodeDto[]>([]);
		let subscriptions = $state<SubscriptionDto[]>([]);
		let groups = $state<GroupDto[]>([]);
		let selectedNodeId = $state<string | null>(null);
		let selectedEdgeId = $state<string | null>(null);
		let loaded = $state(false);
	/**
	 * The stored graph could not be loaded (unreadable document, or one written
	 * by a newer release). The editor must stay closed: rendering an empty canvas
	 * here would let a single Publish replace the live routing with
	 * "everything direct".
	 */
	let loadError = $state<string | null>(null);
		let busy = $state<'load' | 'save' | 'publish' | ''>('');
		let confirmReload = $state(false);
		let openRouteTest = $state(false);
		let savedSnapshot = $state('');
		let undoStack = $state<string[]>([]);
		let redoStack = $state<string[]>([]);
		let pendingBefore = $state<string | null>(null);
		let lastHistoryKey = $state('');
		let lastHistoryAt = $state(0);
		let mobilePanel = $state<'canvas' | 'inspector'>('canvas');
		let libraryOpen = $state(false);
		/* Canvas-first: the inspector opens on selection, but an explicit close wins. */
		let inspectorOpen = $state(false);
		let inspectorDismissed = $state(false);
		let needsRepublish = $state(false);
		let validationToastSignature = '';
	/**
	 * Health/graph warnings the last successful publication came back with.
	 * Nothing here stopped the apply — that is the point: without this banner the
	 * operator never hears that their only healthy node has no failover.
	 */
	let publishWarnings = $state<OrchestrationPlanIssue[]>([]);

	function currentDocument(): OrchestrationDocument {
		return sanitizeDocument(flowNodes, flowEdges, viewport);
	}

	function currentSnapshot(): string {
		const { nodes, edges } = sanitizeDocument(flowNodes, flowEdges, viewport);
		return JSON.stringify({ nodes, edges });
	}

	function setDocument(document: OrchestrationDocument) {
		const decorated = decorateDocument(document);
		flowNodes = decorated.nodes;
		flowEdges = decorated.edges;
		selectedNodeId = null;
		selectedEdgeId = null;
	}

	function refreshDecoration() {
		const selectedNode = selectedNodeId;
		const selectedEdge = selectedEdgeId;
		const decorated = decorateDocument({
			version: ORCHESTRATION_VERSION,
			nodes: flowNodes,
			edges: flowEdges,
			viewport
		});
		flowNodes = decorated.nodes.map((node) => ({
			...node,
			selected: node.id === selectedNode
		}));
		flowEdges = decorated.edges.map((edge) => ({
			...edge,
			selected: edge.id === selectedEdge
		}));
	}

	function pushHistory(before: string, key = '') {
		if (before === currentSnapshot()) return;
		const now = Date.now();
		const merge = Boolean(key && key === lastHistoryKey && now - lastHistoryAt < 700);
		if (!merge) undoStack = [...undoStack.slice(-49), before];
		redoStack = [];
		lastHistoryKey = key;
		lastHistoryAt = now;
	}

	function mutate(mutator: () => void, historyKey = '') {
		const before = currentSnapshot();
		mutator();
		refreshDecoration();
		pushHistory(before, historyKey);
	}

	function beginCanvasChange() {
		pendingBefore ??= currentSnapshot();
	}

	function finishCanvasChange() {
		refreshDecoration();
		if (pendingBefore) pushHistory(pendingBefore);
		pendingBefore = null;
	}

	function restoreSnapshot(snapshot: string) {
		const graph = JSON.parse(snapshot) as Pick<OrchestrationDocument, 'nodes' | 'edges'>;
		setDocument({ version: ORCHESTRATION_VERSION, ...graph, viewport });
		pendingBefore = null;
		lastHistoryKey = '';
	}

	function undo() {
		const previous = undoStack.at(-1);
		if (!previous) return;
		redoStack = [...redoStack.slice(-49), currentSnapshot()];
		undoStack = undoStack.slice(0, -1);
		restoreSnapshot(previous);
	}

	function redo() {
		const next = redoStack.at(-1);
		if (!next) return;
		undoStack = [...undoStack.slice(-49), currentSnapshot()];
		redoStack = redoStack.slice(0, -1);
		restoreSnapshot(next);
	}

	
	function syncNeedsRepublishToast(active: boolean) {
		if (active) {
			toast.warning({
				id: 'needs-republish',
				title: t('flow.needsRepublish'),
				duration: 0
			});
		} else {
			toast.dismiss('needs-republish');
		}
	}

	async function load() {
		busy = 'load';
		loadError = null;
		try {
			const [document, nodeResult, subscriptionResult, groupResult] = await Promise.all([
				getOrchestration(),
				listNodes(),
				listSubscriptions(),
				listGroups()
			]);
			inventoryNodes = nodeResult.nodes;
			subscriptions = subscriptionResult.subscriptions;
			groups = groupResult.groups.map((group) => ({ ...group, members: group.members ?? [] }));
			needsRepublish = document.needs_republish === true;
			syncNeedsRepublishToast(needsRepublish);
			setDocument(document);
			viewport = { ...document.viewport };
			if (viewport.zoom < 0.7) {
				const firstRule = flowNodes
					.filter((node) => node.type === 'rule')
					.reduce<OrchestrationNodeDto | undefined>(
						(first, node) => !first || node.position.y < first.position.y ? node : first,
						undefined
					);
				const anchor = firstRule ?? flowNodes.find((node) => node.type === 'start');
				const zoom = 0.85;
				viewport = {
					x: 48 - (anchor?.position.x ?? 0) * zoom,
					y: 48 - (anchor?.position.y ?? 0) * zoom,
					zoom
				};
			}
			const requestedGroup = page.url.searchParams.get('group');
			if (requestedGroup) {
				const target = flowNodes.find(
					(node) =>
						node.type === 'node_group' &&
						(node.id === requestedGroup ||
							node.data.runtime_group_id === requestedGroup ||
							node.data.sources.some(
								(source) => source.kind === 'group' && source.id === requestedGroup
							))
				);
				if (target) setTimeout(() => selectNode(target.id), 0);
			}
			savedSnapshot = currentSnapshot();
			undoStack = [];
			redoStack = [];
			confirmReload = false;
		} catch (cause) {
			const message =
				cause instanceof ApiClientError ? apiErrorText(cause) : t('flow.loadFailed');
			// Keep the canvas shut: `loaded` stays false so nothing downstream can
			// snapshot an empty graph and publish it over the live config.
			loadError = message;
			toast.error({ title: message });
		} finally {
			busy = '';
			// Never flip `loaded` on a failed load: the editor would mount on an
			// empty graph and enable Save/Publish over the live config.
			if (!loadError) loaded = true;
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
		if ((selectedNodeId || selectedEdgeId) && !inspectorOpen && !inspectorDismissed) {
			inspectorOpen = true;
		}
	});

	function toggleInspector() {
		inspectorOpen = !inspectorOpen;
		inspectorDismissed = !inspectorOpen;
	}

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

	function nextRulePriority(): number {
		return (
			Math.max(
				0,
				...flowNodes
					.filter((node) => node.type === 'rule')
					.map((node) => node.data.priority ?? 0)
			) + 1
		);
	}

	function nextGroupIndex(): number {
		const names = new Set(
			flowNodes
				.filter((node) => node.type === 'node_group')
				.map((node) => node.data.name.trim().toLowerCase())
		);
		let index = flowNodes.filter((node) => node.type === 'node_group').length + 1;
		while (names.has(`proxy_${String(index).padStart(2, '0')}`)) index += 1;
		return index;
	}

	function addNodeAt(kind: AddableNodeKind, position: { x: number; y: number }) {
		let created: OrchestrationNodeDto | null = null;
		mutate(() => {
			created =
				kind === 'rule'
					? createRuleNode(position, nextRulePriority())
					: createGroupNode(position, nextGroupIndex());
			flowNodes = [...flowNodes, created];
			if (kind === 'rule' && created) {
				flowEdges = [
					...flowEdges,
					{ id: `start-${created.id}`, source: 'start', target: created.id }
				];
			}
			if (kind === 'node_group') {
				const directY = 70 + flowNodes.filter((node) => node.type === 'node_group').length * 180;
				flowNodes = flowNodes.map((node) =>
					node.type === 'builtin'
						? { ...node, position: { x: 520, y: directY } }
						: node
				);
			}
		}, `add:${kind}`);
		if (created) {
			const id = (created as OrchestrationNodeDto).id;
			selectNode(id);
			setTimeout(() => selectNode(id), 60);
		}
	}

	function addFromLibrary(kind: AddableNodeKind) {
		if (kind === 'rule') {
			addNodeAt(kind, { x: 280, y: 70 + ruleCount * 145 });
			return;
		}
		addNodeAt(kind, { x: 520, y: 70 + groupCount * 180 });
	}

function updateRule(id: string, patch: Partial<OrchestrationRuleData>) {
			const key = Object.keys(patch)[0] ?? 'data';
			mutate(() => {
				flowNodes = flowNodes.map((node) =>
					node.id === id && node.type === 'rule'
						? { ...node, data: { ...node.data, ...patch } }
						: node
				);
			}, `rule:${id}:${key}`);
		}

function isListDomainKind(kind: string): boolean {
	return kind === 'domain_suffix' || kind === 'domain_full';
}

function mergeDomainMatcher(
	matchers: OrchestrationRuleData['matchers'],
	domains: string[]
): OrchestrationRuleData['matchers'] {
	const index = matchers.findIndex((matcher) => isListDomainKind(matcher.kind));
	if (index < 0) {
		if (matchers.length >= MAX_RULE_MATCHERS) return matchers;
		return [...matchers, { kind: 'domain_suffix', pattern: domains.join(', ') }];
	}
	return matchers.map((matcher, current) => {
		if (current !== index) return matcher;
		const existing = parseDomainList(matcher.pattern);
		const seen = new Set(existing);
		const merged = [...existing];
		for (const domain of domains) {
			if (!seen.has(domain)) {
				seen.add(domain);
				merged.push(domain);
			}
		}
		return { ...matcher, pattern: serializeDomainList(merged) };
	});
}

function stripDomainMatcher(
	matchers: OrchestrationRuleData['matchers'],
	domains: string[]
): OrchestrationRuleData['matchers'] {
	const next: OrchestrationRuleData['matchers'] = matchers
		.map((matcher) =>
			isListDomainKind(matcher.kind)
				? {
						...matcher,
						pattern: serializeDomainList(
							parseDomainList(matcher.pattern).filter((domain) => !domains.includes(domain))
						)
					}
				: matcher
		)
		.filter(
			(matcher) =>
				!(isListDomainKind(matcher.kind) && matcher.pattern === '' && matchers.length > 1)
		);
	return next.length ? next : [{ kind: 'domain_suffix', pattern: '' }];
}

function migrateDomains(
			fromRuleId: string,
			toRuleId: string | null,
			domains: string[],
			outboundId?: string | null
		) {
			if (!domains.length) return;
			if (toRuleId && fromRuleId === toRuleId) return;
			const moving = [
				...new Set(
					domains
						.map((d) => d.trim().toLowerCase().replace(/^\.+|\.+$/g, ''))
						.filter(Boolean)
				)
			];
			if (!moving.length) return;

			let createdId: string | null = null;
			mutate(() => {
				let targetId = toRuleId;
				let nextNodes = [...flowNodes];
				let nextEdges = [...flowEdges];

				if (!targetId) {
					const sourceRule = nextNodes.find(
						(node) => node.id === fromRuleId && node.type === 'rule'
					);
					const sourceY =
						sourceRule && 'position' in sourceRule ? sourceRule.position.y : 70 + ruleCount * 145;
					const created = createRuleNode(
						{ x: 280, y: sourceY + 145 },
						nextRulePriority(),
						'domain_suffix'
					);
					created.data = {
						...created.data,
						matchers: [
							{
								kind: 'domain_suffix',
								pattern: moving.join(', ')
							}
						]
					};
					createdId = created.id;
					targetId = created.id;
					nextNodes = [...nextNodes, created];
					nextEdges = [
						...nextEdges,
						{ id: `start-${created.id}`, source: 'start', target: created.id }
					];
					if (outboundId) {
						nextEdges = setRuleTarget(created.id, outboundId, nextNodes, nextEdges);
					}
				}

				const targetRuleId = targetId!;
				nextNodes = nextNodes.map((node) => {
					if (node.type !== 'rule') return node;
					if (node.id === fromRuleId) {
						return {
							...node,
							data: {
								...node.data,
								matchers: stripDomainMatcher(node.data.matchers, moving)
							}
						};
					}
					if (node.id === targetRuleId && toRuleId) {
						// Existing target: append. New rule already has the domains.
						return {
							...node,
							data: {
								...node.data,
								matchers: mergeDomainMatcher(node.data.matchers, moving)
							}
						};
					}
					return node;
				});

				flowNodes = nextNodes;
				flowEdges = nextEdges;
			}, `migrate:${fromRuleId}:${toRuleId ?? 'new'}`);

			if (createdId) {
				selectNode(createdId);
				setTimeout(() => selectNode(createdId!), 60);
			}
		}

	function updateGroup(id: string, patch: Partial<OrchestrationNodeGroupData>) {
		const key = Object.keys(patch)[0] ?? 'data';
		mutate(() => {
			flowNodes = flowNodes.map((node) =>
				node.id === id && node.type === 'node_group'
					? { ...node, data: { ...node.data, ...patch } }
					: node
			);
		}, `group:${id}:${key}`);
	}

	function updateRuleTarget(ruleId: string, targetId: string | null) {
		mutate(() => {
			flowEdges = setRuleTarget(ruleId, targetId, flowNodes, flowEdges);
		}, `target:${ruleId}`);
	}

	function updateEndTarget(targetId: string | null) {
		mutate(() => {
			flowEdges = setEndTarget(targetId, flowNodes, flowEdges);
		}, 'target:end');
	}

	function deleteElement(kind: 'node' | 'edge', id: string) {
		mutate(() => {
			if (kind === 'node') {
				const node = flowNodes.find((item) => item.id === id);
				if (!node || node.type === 'builtin' || node.type === 'start' || node.type === 'end') return;
				flowNodes = flowNodes.filter((item) => item.id !== id);
				flowEdges = flowEdges.filter((edge) => edge.source !== id && edge.target !== id);
			} else {
				flowEdges = flowEdges.filter((edge) => edge.id !== id);
			}
		}, `delete:${kind}`);
		selectedNodeId = null;
		selectedEdgeId = null;
	}

	function selectNode(id: string) {
		selectedNodeId = id;
		selectedEdgeId = null;
		flowNodes = flowNodes.map((node) => ({ ...node, selected: node.id === id }));
		flowEdges = flowEdges.map((edge) => ({ ...edge, selected: false }));
		if (window.matchMedia('(max-width: 980px)').matches) {
			mobilePanel = 'inspector';
		}
	}

	function focusIssue() {
		const issue = validation.issues.find((item) => item.node_id || item.edge_id);
		if (!issue) return;
		if (issue.node_id) selectNode(issue.node_id);
		else if (issue.edge_id) {
			selectedNodeId = null;
			selectedEdgeId = issue.edge_id;
		}
	}

	function showValidationToast() {
		if (!validation.issues.length) return;
		toast.warning({
			id: 'flow-validation',
			title: t('flow.issueCount', { count: validation.issues.length }),
			description: t('flow.issueTrayHint'),
			duration: 8000,
			action: { label: t('flow.viewIssue'), onclick: focusIssue }
		});
	}

	function addConnection(connection: Connection) {
		if (!connection.source || !connection.target) return;
		if (connection.source === 'end') updateEndTarget(connection.target);
		else if (connection.source !== 'start') updateRuleTarget(connection.source, connection.target);
		else return;
		selectNode(connection.source);
	}

	function arrangeFlow() {
		const before = currentSnapshot();
		setDocument(autoLayout(currentDocument()));
		pushHistory(before, 'layout');
	}

	async function saveDraft() {
		if (loadError || !loaded || busy) return;
		busy = 'save';
		try {
			const saved = await putOrchestration(currentDocument());
			setDocument(saved);
			savedSnapshot = currentSnapshot();
			undoStack = [];
			redoStack = [];
			toast.success({ title: t('flow.draftSaved') });
		} catch (cause) {
			toast.error({ title: cause instanceof ApiClientError ? apiErrorText(cause) : t('flow.saveFailed') });
		} finally {
			busy = '';
		}
	}

	async function publishAndApply() {
		if (loadError || !loaded || busy) return;
		if (!validation.dae_compatible) {
			toast.error({
				title: validation.issues
					.slice(0, 6)
					.map((issue) => t(`flow.validation.${issue.code}`))
					.join('\n')
			});
			return;
		}

		busy = 'publish';
		try {
			const result = await publishOrchestration(currentDocument());
			setDocument(result.document);
			savedSnapshot = currentSnapshot();
			undoStack = [];
			redoStack = [];
			groups = (await listGroups()).groups.map((group) => ({
				...group,
				members: group.members ?? []
			}));
			// A cold apply means dae had to restart, dropping every connection for
			// a moment; a bare "applied" hides that from whoever just clicked.
			toast.success({
				title:
					result.applied.reload_method === 'hot'
						? t('flow.applied')
						: t('flow.appliedWithRestart')
			});
			publishWarnings = result.warnings ?? [];
			needsRepublish = false;
			syncNeedsRepublishToast(false);
		} catch (cause) {
			publishWarnings = [];
			if (cause instanceof ApiClientError && cause.draftSaved) {
				savedSnapshot = currentSnapshot();
				undoStack = [];
				redoStack = [];
				toast.warning({ title: t('flow.draftSavedApplyFailed') });
			}
			toast.error({
				title: cause instanceof ApiClientError ? apiErrorText(cause) : t('flow.saveFailed')
			});
		} finally {
			busy = '';
		}
	}

		function onBeforeUnload(event: BeforeUnloadEvent) {
			if (!dirty || isSessionRedirectPending()) return;
			event.preventDefault();
			event.returnValue = '';
		}

	function onPaletteDragStart(event: DragEvent, kind: AddableNodeKind) {
		event.dataTransfer?.setData('application/chaos-flow-node', kind);
		if (event.dataTransfer) event.dataTransfer.effectAllowed = 'copy';
	}

	const selectedNode = $derived(flowNodes.find((node) => node.id === selectedNodeId) ?? null);
	const selectedEdge = $derived(flowEdges.find((edge) => edge.id === selectedEdgeId) ?? null);
	const validation = $derived(
		validateLocal(currentDocument(), { nodes: inventoryNodes, subscriptions, groups })
	);
	const graphIssues = $derived(validation.issues.filter((issue) => issue.scope === 'graph'));
	const runtimeIssues = $derived(validation.issues.filter((issue) => issue.scope === 'runtime'));
	const dirty = $derived(loaded && currentSnapshot() !== savedSnapshot);
	const groupCount = $derived(flowNodes.filter((node) => node.type === 'node_group').length);
	const ruleCount = $derived(flowNodes.filter((node) => node.type === 'rule').length);
	const directNode = $derived(
		flowNodes.find((node) => node.type === 'builtin' && node.data.builtin === 'direct') ?? null
	);
</script>

<svelte:window onbeforeunload={onBeforeUnload} />

<AppPage variant="editor">
	<PageHeader title={t('flow.title')} meta="chaos / flow">
		{#snippet actions()}
			<div class="runtime-state" class:blocked={!validation.dae_compatible}>
				{#if validation.dae_compatible}
					<Check size={14} strokeWidth={2} aria-hidden="true" />
				{:else}
					<AlertTriangle size={14} strokeWidth={1.8} aria-hidden="true" />
				{/if}
				<span>{validation.dae_compatible ? t('flow.runtime.ready') : t('flow.runtime.blocked')}</span>
			</div>
<Button
					variant="ghost"
					size="icon"
					icon={RefreshCw}
					disabled={!!busy}
					aria-label={t('common.reload')}
					title={t('common.reload')}
					onclick={requestReload}
				/>
				<Button
					variant="ghost"
					icon={FlaskConical}
					disabled={!loaded || !!busy}
					title={
						!validation.dae_compatible ? t('flow.runtime.applyDisabled') : t('flow.test.title')
					}
					data-testid="open-route-test"
					onclick={() => (openRouteTest = true)}
				>
					{t('flow.test.title')}
				</Button>
				<Button
					icon={Save}
					loading={busy === 'save'}
					disabled={!!loadError || !loaded || !dirty || !!busy}
					onclick={() => void saveDraft()}
				>
					{t('flow.saveDraft')}
				</Button>
			<Button
				variant="primary"
				icon={Play}
				loading={busy === 'publish'}
				disabled={!!loadError || !loaded || !validation.dae_compatible || !!busy}
				title={!validation.dae_compatible ? t('flow.runtime.applyDisabled') : t('flow.publishApply')}
				data-testid="publish-orchestration"
				onclick={() => void publishAndApply()}
			>
				{t('flow.publishApply')}
			</Button>
		{/snippet}
	</PageHeader>


	{#if loadError}
		<EmptyState
			icon={AlertTriangle}
			title={t('flow.loadBlocked')}
			description={loadError}
		>
			{#snippet actions()}
				<Button variant="ghost" icon={RefreshCw} disabled={!!busy} onclick={() => void load()}>
					{t('common.retry')}
				</Button>
			{/snippet}
		</EmptyState>
	{:else if !loaded}
		<LoadingState label={t('common.loading')} />
		{:else}
			<div class="mobile-panel-switch">
				<SegmentedControl
					bind:value={mobilePanel}
					label={t('flow.mobilePanel')}
					options={[
						{ value: 'canvas', label: t('flow.canvas.title') },
						{ value: 'inspector', label: t('flow.inspector.title') }
					]}
				/>
			</div>
			<div
				class="editor-shell"
				class:library-open={libraryOpen}
				class:inspector-open={inspectorOpen}
				class:show-inspector={mobilePanel === 'inspector'}
			>
			<aside id="flow-node-library" class="node-library" aria-label={t('flow.library.title')}>
				<header>
					<span>{t('flow.library.title')}</span>
					<strong>{t('flow.library.document')}</strong>
				</header>

				<section class="library-section">
					<div class="library-heading">
						<span>{t('flow.library.available')}</span>
						<em>{ruleCount + groupCount}</em>
					</div>
					<div class="palette-list">
						<button
							type="button"
							class="palette-node"
							draggable="true"
							data-testid="add-rule"
							ondragstart={(event) => onPaletteDragStart(event, 'rule')}
							onclick={() => addFromLibrary('rule')}
						>
							<ListFilter size={17} strokeWidth={1.8} aria-hidden="true" />
							<span><strong>{t('flow.node.rule')}</strong><small>RULE</small></span>
							<Plus size={14} strokeWidth={1.8} aria-hidden="true" />
						</button>
						<button
							type="button"
							class="palette-node"
							draggable="true"
							data-testid="add-group"
							ondragstart={(event) => onPaletteDragStart(event, 'node_group')}
							onclick={() => addFromLibrary('node_group')}
						>
							<Boxes size={17} strokeWidth={1.8} aria-hidden="true" />
							<span><strong>{t('flow.node.group')}</strong><small>NODE GROUP</small></span>
							<Plus size={14} strokeWidth={1.8} aria-hidden="true" />
						</button>
					</div>
				</section>

				<section class="library-section fixed-section">
					<div class="library-heading"><span>{t('flow.library.fixed')}</span></div>
					<button
						type="button"
						class="fixed-outbound"
						disabled={!directNode}
						onclick={() => directNode && selectNode(directNode.id)}
					>
						<LockKeyhole size={16} strokeWidth={1.8} aria-hidden="true" />
						<span><strong>DIRECT</strong><small>{t('flow.direct.fallback')}</small></span>
					</button>
				</section>

<section class="library-section resource-summary">
						<div class="library-heading"><span>{t('flow.library.resources')}</span></div>
						<dl>
							<div><dt><Server size={13} strokeWidth={1.8} />{t('flow.source.nodes')}</dt><dd>{inventoryNodes.length}</dd></div>
							<div><dt><RadioTower size={13} strokeWidth={1.8} />{t('flow.source.subscriptions')}</dt><dd>{subscriptions.length}</dd></div>
							<div><dt><Layers3 size={13} strokeWidth={1.8} />{t('flow.source.groups')}</dt><dd>{groups.length}</dd></div>
						</dl>
					</section>

					<footer class:blocked={runtimeIssues.length > 0}>
						<span>DATA PLANE</span>
						<strong>DIRECT FALLBACK</strong>
					</footer>
				</aside>

			<section class="canvas-column">
				<div class="canvas-toolbar">
					<div class="canvas-meta">
						<span>{t('flow.canvas.title')}</span>
						<strong>{t('flow.canvas.summary', { rules: ruleCount, groups: groupCount })}</strong>
					</div>
					<div class="toolbar-actions">
						<Button class="panel-toggle" variant={libraryOpen ? 'secondary' : 'ghost'} size="icon" icon={PanelLeft} aria-label={t('flow.library.title')} title={t('flow.library.title')} aria-expanded={libraryOpen} aria-controls="flow-node-library" onclick={() => (libraryOpen = !libraryOpen)} />
						<Button class="panel-toggle inspector-toggle" variant={inspectorOpen ? 'secondary' : 'ghost'} size="icon" icon={PanelRight} aria-label={t('flow.inspector.title')} title={t('flow.inspector.title')} aria-expanded={inspectorOpen} aria-controls="flow-inspector" onclick={toggleInspector} />
						<span class="toolbar-divider"></span>
						<Button variant="ghost" size="icon" icon={Undo2} disabled={!undoStack.length || !!busy} aria-label={t('flow.undo')} title={t('flow.undo')} onclick={undo} />
						<Button variant="ghost" size="icon" icon={Redo2} disabled={!redoStack.length || !!busy} aria-label={t('flow.redo')} title={t('flow.redo')} onclick={redo} />
						<span class="toolbar-divider"></span>
						<Button variant="ghost" size="icon" icon={LayoutGrid} disabled={!!busy} aria-label={t('flow.autoLayout')} title={t('flow.autoLayout')} onclick={arrangeFlow} />
						<Button variant="ghost" size="icon" icon={ListFilter} disabled={!!busy} aria-label={t('flow.addRule')} title={t('flow.addRule')} onclick={() => addFromLibrary('rule')} />
						<Button variant="ghost" size="icon" icon={Plus} disabled={!!busy} aria-label={t('flow.addGroup')} title={t('flow.addGroup')} onclick={() => addFromLibrary('node_group')} />
					</div>
				</div>

				{#if publishWarnings.length}
					<div class="publish-warnings" role="status">
						<div class="publish-warnings-head">
							<AlertTriangle size={14} strokeWidth={1.8} aria-hidden="true" />
							<strong>{t('flow.publishWarnings', { count: publishWarnings.length })}</strong>
							<button
								type="button"
								class="publish-warnings-dismiss"
								onclick={() => (publishWarnings = [])}
							>
								{t('flow.dismiss')}
							</button>
						</div>
						<ul>
							{#each publishWarnings as issue (issue.code + (issue.node_id ?? '') + issue.message)}
								<li title={issue.message}>{t(`flow.planIssue.${issue.code}`)}</li>
							{/each}
						</ul>
					</div>
				{/if}

				<div class="canvas-body">
					<OrchestrationCanvas
						bind:nodes={flowNodes}
						bind:edges={flowEdges}
						bind:viewport
						bind:selectedNodeId
						bind:selectedEdgeId
						onaddnode={addNodeAt}
						onconnectrequest={addConnection}
						onselectnode={selectNode}
						onbeforechange={beginCanvasChange}
						onchange={finishCanvasChange}
					/>
				</div>

				<footer class="canvas-status">
					<div><span class:active={dirty}></span>{dirty ? t('common.unsavedChanges') : t('flow.draftSavedState')}</div>
					<div class="canvas-hint">{validation.issues.length ? t('flow.issueCount', { count: validation.issues.length }) : t('flow.canvas.gestures')}</div>
					<div>ZOOM {Math.round(viewport.zoom * 100)}%</div>
				</footer>
			</section>

			<OrchestrationInspector
				node={selectedNode}
				edge={selectedEdge}
				flowNodes={flowNodes}
				flowEdges={flowEdges}
				{inventoryNodes}
				{subscriptions}
				{groups}
				issues={validation.issues}
				busy={!!busy}
onupdaterule={updateRule}
					onupdategroup={updateGroup}
					onsettarget={updateRuleTarget}
					onsetendtarget={updateEndTarget}
					ondelete={deleteElement}
					onselectnode={selectNode}
					onmigratedomains={migrateDomains}
				/>
		</div>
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

	<RouteTestPanel
		bind:open={openRouteTest}
		document={currentDocument()}
		disabled={!!busy || !validation.dae_compatible}
	/>
	
	<style>


	.runtime-state {
		display: inline-flex;
		align-items: center;
		gap: 0.35rem;
		min-height: 2.25rem;
		padding: 0 0.65rem;
		border-left: 1px solid var(--line);
			color: var(--ink-muted);
			font-family: var(--font-mono);
			font-size: 0.62rem;
			font-weight: 700;
		}

		.runtime-state.blocked {
		color: var(--ink);
		text-decoration: underline dotted;
	}

		.editor-shell {
			--library-width: 0rem;
			--inspector-width: 0rem;
			display: grid;
			grid-template-columns: var(--library-width) minmax(0, 1fr) var(--inspector-width);
			grid-template-rows: minmax(0, 1fr);
			grid-template-areas: 'library canvas inspector';
			/* Consume remaining AppPage height; do not use 100vh magic offsets. */
			flex: 1 1 0;
			min-height: 0;
			border: 1px solid var(--line);
			border-radius: var(--radius-lg);
			background: var(--surface);
			overflow: hidden;
		}

	.editor-shell.library-open { --library-width: 12rem; }
	.editor-shell.inspector-open { --inspector-width: clamp(15rem, 21vw, 20rem); }

	.editor-shell:not(.library-open) .node-library { display: none; }
	.editor-shell :global(.inspector) { grid-area: inspector; overscroll-behavior: contain; }
	.editor-shell:not(.inspector-open) :global(.inspector) { display: none; }

	.mobile-panel-switch { display: none; }

	.node-library {
		grid-area: library;
		overscroll-behavior: contain;
		display: flex;
		min-width: 0;
		min-height: 0;
		flex-direction: column;
		border-right: 1px solid var(--line);
		background: var(--surface);
		overflow-y: auto;
	}

		.node-library > header {
			min-height: 4rem;
			padding: 0.7rem var(--space-3);
			border-bottom: 1px solid var(--line);
		}

	.node-library > header span,
	.node-library > header strong {
		display: block;
	}

	.node-library > header span,
	.library-heading span,
	.node-library > footer span {
		color: var(--ink-faint);
		font-family: var(--font-mono);
		font-size: 0.57rem;
		font-weight: 700;
		text-transform: uppercase;
	}

	.node-library > header strong {
		margin-top: 0.15rem;
		font-size: 0.78rem;
	}

.library-section {
			padding: var(--space-3);
			border-bottom: 1px solid var(--line);
		}

		.library-heading {
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: var(--space-2);
		margin-bottom: var(--space-2);
	}

	.library-heading em {
		color: var(--ink-muted);
		font-family: var(--font-mono);
		font-size: 0.6rem;
		font-style: normal;
	}

	.palette-list {
		display: flex;
		flex-direction: column;
		gap: var(--space-2);
	}

		.palette-node,
		.fixed-outbound {
			display: grid;
			grid-template-columns: auto minmax(0, 1fr) auto;
			align-items: center;
			gap: var(--space-2);
			width: 100%;
			min-height: 3.5rem;
			padding: 0.55rem 0.6rem;
			border: 1px solid var(--line-strong);
			border-radius: var(--radius-md);
			background: var(--surface);
			color: var(--ink);
			text-align: left;
		}

	.palette-node:hover,
	.fixed-outbound:hover:not(:disabled) {
		border-color: var(--ink);
		background: var(--surface-subtle);
	}

	.palette-node strong,
	.palette-node small,
	.fixed-outbound strong,
	.fixed-outbound small {
		display: block;
	}

	.palette-node strong,
	.fixed-outbound strong {
		font-size: 0.72rem;
	}

	.palette-node small,
	.fixed-outbound small {
		margin-top: 0.06rem;
		color: var(--ink-faint);
		font-family: var(--font-mono);
		font-size: 0.52rem;
	}

	.fixed-outbound {
		grid-template-columns: auto minmax(0, 1fr);
		background: var(--surface-subtle);
	}

	.resource-summary dl {
		margin: 0;
	}

	.resource-summary dl div {
		display: flex;
		align-items: center;
		justify-content: space-between;
		min-height: 2rem;
		border-bottom: 1px solid var(--line);
	}

	.resource-summary dl div:last-child {
		border-bottom: 0;
	}

	.resource-summary dt {
		display: flex;
		align-items: center;
		gap: 0.35rem;
		color: var(--ink-muted);
		font-size: 0.66rem;
	}

	.resource-summary dd {
		margin: 0;
		font-family: var(--font-mono);
		font-size: 0.64rem;
		font-weight: 700;
	}

	.node-library > footer {
		margin-top: auto;
		padding: var(--space-3);
		border-top: 1px solid var(--line);
	}

	.node-library > footer strong {
		display: block;
		margin-top: 0.12rem;
		font-size: 0.68rem;
	}

	.node-library > footer.blocked {
		background: var(--danger-surface);
	}

	.canvas-column {
		grid-area: canvas;
		display: flex;
		flex-direction: column;
		min-width: 0;
		min-height: 0;
	}

	.canvas-toolbar,
	.canvas-status {
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: var(--space-3);
		flex-shrink: 0;
		padding: 0 var(--space-3);
		background: var(--surface);
	}

	.canvas-toolbar {
		flex-wrap: wrap;
		gap: var(--space-1) var(--space-3);
		min-height: 3.25rem;
		padding-block: var(--space-1);
		border-bottom: 1px solid var(--line);
	}

	.canvas-meta span,
	.canvas-meta strong {
		display: block;
	}

	.canvas-meta span {
		color: var(--ink-faint);
		font-family: var(--font-mono);
		font-size: 0.57rem;
		font-weight: 700;
	}

	.canvas-meta strong {
		margin-top: 0.1rem;
		font-family: var(--font-mono);
		font-size: 0.64rem;
	}

	.toolbar-actions {
		display: flex;
		align-items: center;
		gap: 0.1rem;
	}

	.toolbar-divider {
		width: 1px;
		height: 1.5rem;
		margin: 0 var(--space-1);
		background: var(--line);
	}

	.canvas-body {
		flex: 1 1 0;
		min-width: 0;
		min-height: 0;
	}

	.publish-warnings {
		display: flex;
		flex-direction: column;
		gap: 0.35rem;
		padding: 0.6rem 0.9rem;
		border-bottom: 1px solid var(--line);
		background: var(--surface-subtle);
		font-size: 0.62rem;
	}

	.publish-warnings-head {
		display: flex;
		align-items: center;
		gap: 0.4rem;
		color: var(--warn);
		font-family: var(--font-mono);
		letter-spacing: 0.08em;
		text-transform: uppercase;
	}

	.publish-warnings ul {
		margin: 0;
		padding: 0 0 0 1.1rem;
		display: grid;
		gap: 0.2rem;
	}

	.publish-warnings li {
		color: var(--ink-muted);
		line-height: 1.5;
	}

	.publish-warnings-dismiss {
		margin-left: auto;
		padding: 0 0.2rem;
		border: 0;
		background: none;
		color: var(--ink-muted);
		font: inherit;
		letter-spacing: 0;
		text-transform: none;
		cursor: pointer;
	}

	.publish-warnings-dismiss:hover {
		color: var(--ink);
	}

	.canvas-status {
		min-height: 2.1rem;
		border-top: 1px solid var(--line);
		color: var(--ink-muted);
		font-family: var(--font-mono);
		font-size: 0.57rem;
	}

	.canvas-status > div:first-child {
		display: flex;
		align-items: center;
		gap: 0.4rem;
	}

	.canvas-status > div:first-child span {
		width: 0.42rem;
		height: 0.42rem;
		border: 1px solid var(--line-strong);
		border-radius: 50%;
	}

	.canvas-status > div:first-child span.active {
		border-color: var(--ink);
		background: var(--ink);
	}

	@media (max-width: 980px) {
		.mobile-panel-switch { display: block; }
		.mobile-panel-switch :global(.segments) { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); width: 100%; }
		.editor-shell {
			grid-template-areas: 'library canvas';
			grid-template-columns: var(--library-width) minmax(0, 1fr);
			flex: 1 0 auto;
			height: clamp(25rem, 69dvh, 48rem);
		}

		.editor-shell:not(.show-inspector) :global(.inspector) { display: none; }
		.editor-shell.show-inspector { grid-template-areas: 'inspector'; grid-template-columns: minmax(0, 1fr); }
		.editor-shell.show-inspector .node-library,
		.editor-shell.show-inspector .canvas-column { display: none; }
		.editor-shell.show-inspector :global(.inspector) { display: flex; border-left: 0; }
		.toolbar-actions :global(.inspector-toggle) { display: none; }
	}

	@media (max-width: 700px) {
		.runtime-state {
			order: 10;
			width: 100%;
			border-top: 1px solid var(--line);
			border-left: 0;
		}

		.editor-shell { grid-template-areas: 'canvas'; grid-template-columns: minmax(0, 1fr); }
		.editor-shell .node-library,
		.toolbar-actions :global(.panel-toggle),
		.toolbar-actions .toolbar-divider:first-of-type,
		.canvas-hint { display: none; }
	}
</style>
