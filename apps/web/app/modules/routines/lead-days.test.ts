import { test } from 'node:test';
import assert from 'node:assert/strict';
import { MAX_LEAD_DAYS, isLeadDaysValid } from './lead-days';

test('MAX_LEAD_DAYS is the planner horizon the server enforces', () => {
  assert.equal(MAX_LEAD_DAYS, 30);
});

test('isLeadDaysValid: the cap itself is valid, one past it is not', () => {
  assert.equal(isLeadDaysValid('0'), true);
  assert.equal(isLeadDaysValid(String(MAX_LEAD_DAYS)), true);
  assert.equal(isLeadDaysValid(String(MAX_LEAD_DAYS + 1)), false);
});

test('isLeadDaysValid: a mid-range value is valid', () => {
  assert.equal(isLeadDaysValid(String(MAX_LEAD_DAYS / 2)), true);
});

test('isLeadDaysValid: rejects empty, negative, fractional and junk input', () => {
  for (const raw of ['', '   ', '-1', '1.5', 'abc', '2d']) {
    assert.equal(isLeadDaysValid(raw), false, `raw: ${JSON.stringify(raw)}`);
  }
});

test('isLeadDaysValid: surrounding whitespace is tolerated', () => {
  assert.equal(isLeadDaysValid(' 7 '), true);
  assert.equal(isLeadDaysValid(` ${MAX_LEAD_DAYS} `), true);
  assert.equal(isLeadDaysValid(` ${MAX_LEAD_DAYS + 1} `), false);
});
