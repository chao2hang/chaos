import assert from 'node:assert/strict';
import { test } from 'node:test';
import type { OrchestrationDocument } from './api.ts';
import {
	createDirectBuiltin,
	createEndNode,
	createRuleNode,
	createStartNode,
	decorateDocument,
	snapshotDocument
} from './orchestration.ts';

const viewport = { x: 0, y: 0, zoom: 1 };

for (const version of [4, 5] as const) {
	test(`V${version} inverted matcher survives an editor round trip and pattern change`, () => {
		const rule = createRuleNode({ x: 0, y: 0 }, 1);
		const matcher = { kind: 'domain_suffix', pattern: 'Example.com', invert: true };
		const rawRule = {
			...rule,
			data: version === 4 ? { matcher, priority: 1 } : { ...rule.data, matchers: [matcher] }
		};
		const document: OrchestrationDocument = JSON.parse(
			JSON.stringify({ version, nodes: [rawRule], edges: [], viewport })
		);

		const decorated = decorateDocument(document);
		const edited = decorated.nodes[0];
		assert.equal(edited.type, 'rule');
		if (edited.type !== 'rule') assert.fail('expected a rule node');
		assert.deepEqual(edited.data.matchers, [
			{ kind: 'domain_suffix', pattern: 'example.com', invert: true }
		]);
		edited.data.matchers[0] = { ...edited.data.matchers[0], pattern: 'New.example.com' };

		const saved = JSON.parse(snapshotDocument(decorated));
		assert.deepEqual(saved.nodes[0].data.matchers, [
			{ kind: 'domain_suffix', pattern: 'new.example.com', invert: true }
		]);
	});
}

test('editing a current draft does not turn a missing fallback into direct', () => {
	const document: OrchestrationDocument = {
		version: 5,
		nodes: [createStartNode(), createEndNode(), createDirectBuiltin({ x: 0, y: 0 })],
		edges: [],
		viewport
	};
	assert.deepEqual(decorateDocument(document).edges, []);
	const direct = { id: 'end-direct', source: 'end', target: 'direct' };
	assert.deepEqual(JSON.parse(snapshotDocument(decorateDocument({ ...document, edges: [direct] }))).edges, [direct]);
});
