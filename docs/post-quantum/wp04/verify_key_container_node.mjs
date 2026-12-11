// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { createCipheriv, createDecipheriv, randomBytes, scryptSync } from 'node:crypto';
import { existsSync, mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const [mgo = 'mgo'] = process.argv.slice(2);
const prefix = Buffer.alloc(19);
prefix.write('MGOPQKEY');
prefix.set([1, 1, 15], 8);
prefix.writeUInt32LE(8, 11);
prefix.writeUInt32LE(1, 15);
const headerBytes = 79;
const ciphertextBytes = 48;
const tagBytes = 16;

function keyFor(password, salt) {
  return scryptSync(password, salt, 32, { N: 32768, r: 8, p: 1, maxmem: 64 * 1024 ** 2 });
}

function decrypt(container, password, address) {
  assert(container.length === headerBytes + 1 + ciphertextBytes, 'Invalid container size');
  const header = container.subarray(0, headerBytes);
  assert(header.subarray(0, prefix.length).equals(prefix), 'Invalid V1 header profile');
  assert(container[headerBytes] === ciphertextBytes, 'Noncanonical ciphertext length');
  const salt = header.subarray(19, 35);
  const nonce = header.subarray(35, 47);
  const ciphertext = container.subarray(headerBytes + 1, container.length - tagBytes);
  const tag = container.subarray(container.length - tagBytes);
  const key = keyFor(password, salt);
  let plaintext;
  try {
    const decipher = createDecipheriv('aes-256-gcm', key, nonce, { authTagLength: tagBytes });
    decipher.setAAD(header);
    decipher.setAuthTag(tag);
    plaintext = decipher.update(ciphertext);
    assert(decipher.final().length === 0, 'Unexpected plaintext remainder');
    assert(plaintext.length === 32, 'Invalid plaintext length');
    assert(header.subarray(47).equals(address), 'Authenticated header has an unexpected address');
    return Buffer.from(plaintext);
  } finally {
    plaintext?.fill(0);
    key.fill(0);
  }
}

function encrypt(seed, password, address) {
  const salt = randomBytes(16);
  const nonce = randomBytes(12);
  const header = Buffer.concat([prefix, salt, nonce, address]);
  const key = keyFor(password, salt);
  try {
    const cipher = createCipheriv('aes-256-gcm', key, nonce, { authTagLength: tagBytes });
    cipher.setAAD(header);
    const payload = Buffer.concat([cipher.update(seed), cipher.final(), cipher.getAuthTag()]);
    assert(payload.length === ciphertextBytes, 'Unexpected encrypted payload size');
    return Buffer.concat([header, Buffer.from([payload.length]), payload]);
  } finally {
    key.fill(0);
  }
}

function command(dir, op, args, expectedError) {
  const result = spawnSync(mgo, ['keytool', '--json', 'pq', op, ...args], {
    cwd: dir,
    encoding: 'utf8',
    timeout: 45_000,
    maxBuffer: 64 * 1024,
    env: { ...process.env, RUST_LOG: 'off' },
  });
  assert(!result.error && !result.signal, 'Mango keytool did not complete');
  if (expectedError !== undefined) {
    assert(result.status === 1 && result.stdout.includes(expectedError), 'Unexpected keytool rejection');
    return;
  }
  assert(result.status === 0, 'Mango keytool unexpectedly failed');
  let identity;
  try {
    identity = JSON.parse(result.stdout);
  } catch {
    assert.fail('Keytool did not return a single JSON identity');
  }
  assert(identity && Object.keys(identity).sort().join(',') ===
    'address,container_version,profile,public_key', 'Unexpected public identity fields');
  assert(identity.profile === 'mldsa65-v1' && identity.container_version === 1 &&
    /^0x[0-9a-f]{64}$/.test(identity.address) &&
    Buffer.from(identity.public_key, 'base64').length === 1952, 'Invalid V1 public identity');
  return identity;
}

function privateWrite(dir, name, bytes) {
  writeFileSync(join(dir, name), bytes, { mode: 0o600, flag: 'wx' });
}

function passwordFile(dir, name, ending) {
  const password = randomBytes(24);
  password[password.length - 1] |= 0x80;
  const withEnding = Buffer.concat([password, Buffer.from(ending)]);
  try {
    privateWrite(dir, name, withEnding);
    return password;
  } finally {
    withEnding.fill(0);
  }
}

const dir = mkdtempSync(join(tmpdir(), 'mango-pq-container-'));
const secrets = [];
try {
  assert((statSync(dir).mode & 0o777) === 0o700, 'The temporary directory is not owner-private');
  const keep = (bytes) => { secrets.push(bytes); return bytes; };
  const originalPassword = keep(passwordFile(dir, 'original-password', '\r\n'));
  const backupPassword = keep(passwordFile(dir, 'backup-password', '\n'));
  const nodePassword = keep(passwordFile(dir, 'node-password', ''));
  const restorePassword = keep(passwordFile(dir, 'restore-password', '\r\n'));

  const generated = command(dir, 'generate', ['--out', 'original.pq', '--password-file', 'original-password']);
  const expected = generated.address;
  const address = Buffer.from(expected.slice(2), 'hex');
  const backup = command(dir, 'backup', [
    '--key-file', 'original.pq', '--password-file', 'original-password',
    '--expected-address', expected, '--out', 'backup.pq', '--backup-password-file', 'backup-password',
  ]);
  assert.deepEqual(backup, generated);

  const read = (name) => readFileSync(join(dir, name));
  const original = read('original.pq');
  const backedUp = read('backup.pq');
  const seed = keep(decrypt(original, originalPassword, address));
  const backupSeed = keep(decrypt(backedUp, backupPassword, address));
  assert(seed.equals(backupSeed), 'Rust backup changed the decrypted seed');
  assert(!original.subarray(19, 35).equals(backedUp.subarray(19, 35)), 'Backup reused its salt');
  assert(!original.subarray(35, 47).equals(backedUp.subarray(35, 47)), 'Backup reused its nonce');
  assert.throws(() => decrypt(backedUp, originalPassword, address));
  for (const offset of [47, headerBytes + 1]) {
    const damaged = Buffer.from(backedUp);
    damaged[offset] ^= 1;
    assert.throws(() => decrypt(damaged, backupPassword, address));
    const file = 'damaged-' + offset + '.pq';
    privateWrite(dir, file, damaged);
    command(dir, 'inspect', ['--key-file', file, '--password-file', 'backup-password'],
      'Container authentication failed');
  }

  privateWrite(dir, 'node.pq', encrypt(backupSeed, nodePassword, address));
  assert.deepEqual(command(dir, 'inspect', ['--key-file', 'node.pq', '--password-file', 'node-password']),
    generated);
  command(dir, 'restore', [
    '--backup-file', 'node.pq', '--backup-password-file', 'backup-password',
    '--expected-address', expected, '--out', 'refused.pq', '--password-file', 'restore-password',
  ], 'Container authentication failed');
  assert(!existsSync(join(dir, 'refused.pq')), 'Wrong password published an output');

  const restored = command(dir, 'restore', [
    '--backup-file', 'node.pq', '--backup-password-file', 'node-password',
    '--expected-address', expected, '--out', 'restored.pq', '--password-file', 'restore-password',
  ]);
  assert.deepEqual(restored, generated);
  assert((statSync(join(dir, 'restored.pq')).mode & 0o777) === 0o600, 'Restored container mode differs');
  const restoredSeed = keep(decrypt(read('restored.pq'), restorePassword, address));
  assert(seed.equals(restoredSeed), 'Cross-implementation restore changed the decrypted seed');
  console.log(JSON.stringify({
    status: 'passed',
    node_version: process.versions.node,
    openssl_version: process.versions.openssl,
    rust_to_node: true,
    node_to_rust: true,
    restored_identity: true,
    wrong_password_refused: true,
    damaged_header_and_payload_refused: true,
    public_identity_output_checked: true,
  }));
} finally {
  for (const secret of secrets) secret.fill(0);
  rmSync(dir, { recursive: true, force: true });
}
