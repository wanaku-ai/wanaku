import assert from 'node:assert/strict';
import { test } from 'node:test';
import { FAILURE_RANGES, formatAverage, guidanceFor, rangeStart } from './evaluator-detail.ts';

const NOW = Date.parse('2026-09-14T12:00:00Z');

test('rangeStart subtracts the range from the current time', () => {
  assert.equal(rangeStart('1h', NOW), '2026-09-14T11:00:00.000Z');
  assert.equal(rangeStart('24h', NOW), '2026-09-13T12:00:00.000Z');
  assert.equal(rangeStart('7d', NOW), '2026-09-07T12:00:00.000Z');
});

test('rangeStart has no start time for all retained events', () => {
  assert.ok(FAILURE_RANGES.some(({ id }) => id === 'all'));
  assert.equal(rangeStart('all', NOW), undefined);
});

test('formatAverage separates a missing average from a fast one', () => {
  assert.equal(formatAverage({ count: 0, total_ms: 0, avg_ms: 0 }), 'No samples');
  assert.equal(formatAverage({ count: 2, total_ms: 0.5, avg_ms: 0.25 }), '0.25 ms');
  assert.equal(formatAverage({ count: 2, total_ms: 2469, avg_ms: 1234.5 }), '1235 ms');
});

test('guidanceFor explains known reason codes and has a fallback', () => {
  assert.match(guidanceFor('evaluator_remote_timeout'), /did not answer in time/);
  assert.match(guidanceFor('evaluator_new_reason'), /server logs/);
});
