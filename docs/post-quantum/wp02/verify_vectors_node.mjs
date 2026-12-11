// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const [fixturePath = new URL('./transaction-v1.json', import.meta.url), openssl = 'openssl'] =
  process.argv.slice(2);
const vector = JSON.parse(readFileSync(fixturePath, 'utf8'));
const context = Buffer.from('Mango-Account-MLDSA65-Transaction-v1', 'ascii');
const addressDomain = Buffer.from('Mango-Account-MLDSA65-Address-v1\0', 'ascii');
const spki = Buffer.from('308207b2300b0609608648016503040312038207a100', 'hex');

function hex(field, length) {
  const value = vector[field];
  assert(typeof value === 'string' && /^[a-f0-9]+$/.test(value), `Invalid hex in ${field}`);
  assert.equal(value.length, length * 2, `Wrong length for ${field}`);
  return Buffer.from(value, 'hex');
}

function sameBase64(field, bytes) {
  // Node's base64 decoder accepts several noncanonical forms. Match the canonical text.
  assert.equal(vector[field], bytes.toString('base64'), `Noncanonical or different ${field}`);
}

function u64(field) {
  const value = vector[field];
  assert(Number.isSafeInteger(value) && value >= 0, `Invalid fixture integer ${field}`);
  const result = Buffer.alloc(8);
  result.writeBigUInt64LE(BigInt(value));
  return result;
}

function vectorPrefix(length) {
  const result = [];
  for (; length >= 0x80; length >>>= 7) result.push((length & 0x7f) | 0x80);
  result.push(length);
  return Buffer.from(result);
}

function run(args, input) {
  const result = spawnSync(openssl, args, { input, timeout: 10000 });
  if (result.error) throw result.error;
  assert.equal(result.signal, null, `OpenSSL terminated with ${result.signal}`);
  return result;
}

function keccak(bytes) {
  const result = run(['dgst', '-keccak-256', '-binary'], bytes);
  assert.equal(result.status, 0, result.stderr.toString());
  assert.equal(result.stdout.length, 32);
  return result.stdout;
}

function transcript(genesis, intent) {
  const length = Buffer.alloc(4);
  length.writeUInt32LE(intent.length);
  return Buffer.concat([Buffer.from([1]), genesis, Buffer.from([0]), length, intent]);
}

assert.equal(vector.profile, 'mango-ml-dsa-65-transaction-draft-v1');
assert.equal(vector.context_ascii, context.toString('ascii'));
const genesis = hex('genesis_hex', 32);
const alternate = hex('alternate_genesis_hex', 32);
assert(genesis.subarray(0, 4).equals(alternate.subarray(0, 4)) && !genesis.equals(alternate));
const publicKey = hex('public_key_hex', 1952);
const signature = hex('signature_hex', 3309);
const sender = keccak(Buffer.concat([addressDomain, publicKey]));
assert.deepEqual(sender, hex('sender_address_hex', 32));

const transaction = Buffer.concat([
  Buffer.from([0, 0, 1, 0, 32]),
  hex('recipient_address_hex', 32),
  Buffer.from([1, 1, 1, 0, 1, 0, 0]),
  sender,
  Buffer.from([1]),
  hex('gas_object_id_hex', 32),
  u64('gas_object_sequence'),
  Buffer.from([32]),
  hex('gas_object_digest_hex', 32),
  sender,
  u64('gas_price'),
  u64('gas_budget'),
  Buffer.from([0]),
]);
assert.deepEqual(transaction, hex('transaction_data_hex', 199));
const intent = Buffer.concat([Buffer.alloc(3), transaction]);
assert.deepEqual(intent, hex('intent_message_hex', intent.length));
const message = transcript(genesis, intent);
assert.deepEqual(message, hex('signing_message_hex', message.length));
assert.deepEqual(keccak(Buffer.concat([Buffer.from('TransactionData::'), transaction])),
  hex('transaction_digest_hex', 32));

const draft = Buffer.concat([Buffer.from([0xff, 1]), signature, publicKey]);
sameBase64('authenticator_base64', draft);
sameBase64('authenticator_bcs_base64', Buffer.concat([vectorPrefix(draft.length), draft]));

const directory = mkdtempSync(join(tmpdir(), 'mango-wp06-public-'));
const publicPath = join(directory, 'public.der');
const signaturePath = join(directory, 'signature.bin');
const messagePath = join(directory, 'message.bin');
try {
  writeFileSync(publicPath, Buffer.concat([spki, publicKey]));
  writeFileSync(signaturePath, signature);
  const checks = [
    ['correct_message', message, context, 0],
    ['wrong_full_genesis', transcript(alternate, intent), context, 1],
    ['wrong_context', message, Buffer.concat([context, Buffer.from('-other')]), 1],
  ];
  const verification = {};
  for (const [label, bytes, ctx, expected] of checks) {
    writeFileSync(messagePath, bytes);
    const result = run(['pkeyutl', '-verify', '-rawin', '-pubin', '-keyform', 'DER',
      '-inkey', publicPath, '-sigfile', signaturePath, '-in', messagePath,
      '-pkeyopt', `hexcontext-string:${ctx.toString('hex')}`]);
    assert.equal(result.status, expected, `Unexpected verification status for ${label}: ${result.stderr}`);
    assert.equal(result.stdout.toString().trim(), expected === 0
      ? 'Signature Verified Successfully' : 'Signature Verification Failure');
    verification[label] = result.status;
  }
  console.log(JSON.stringify({ status: 'passed', codec: 'node', node: process.version,
    profile: vector.profile, exact_transaction_bytes: transaction.length, draft_authenticator_bytes: draft.length,
    verification }));
} finally {
  rmSync(directory, { recursive: true, force: true });
}
