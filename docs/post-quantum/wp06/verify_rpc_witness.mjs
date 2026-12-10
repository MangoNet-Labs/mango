// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

const localV1Discriminator = 0xf1;
const classicalLayouts = [
  { scheme: 'ED25519', publicKeyBytes: 32 },
  { scheme: 'K1', publicKeyBytes: 33 },
  { scheme: 'R1', publicKeyBytes: 33 },
];

function requireEqual(condition, message) {
  if (!condition) throw new Error(message);
}

function base64Bytes(value) {
  requireEqual(typeof value === 'string' && value.length <= 192 * 1024, 'Invalid Base64 size');
  const binary = atob(value);
  requireEqual(btoa(binary) === value, 'Noncanonical Base64');
  return Uint8Array.from(binary, (character) => character.charCodeAt(0));
}

function bytesEqual(left, right) {
  return left.length === right.length && left.every((byte, index) => byte === right[index]);
}

function hex(bytes) {
  return Array.from(bytes, (byte) => byte.toString(16).padStart(2, '0')).join('');
}

export function parseAccountAuthenticator(encoded) {
  const bytes = base64Bytes(encoded);
  if (bytes[0] === localV1Discriminator) {
    requireEqual(bytes[1] === 1 && bytes.length === 5263, 'Invalid ML-DSA-65 V1 authenticator');
    return { scheme: 'ML-DSA-65-V1', bytes, signature: bytes.subarray(2, 3311),
      publicKey: bytes.subarray(3311) };
  }
  const layout = classicalLayouts[bytes[0]];
  requireEqual(layout && bytes.length === 65 + layout.publicKeyBytes, 'Unsupported or malformed authenticator');
  return { scheme: layout.scheme, bytes, signature: bytes.subarray(1, 65),
    publicKey: bytes.subarray(65) };
}

function singleSignatureIntent(raw, authenticator) {
  const length = [];
  for (let value = authenticator.length; ; value >>>= 7) {
    length.push((value & 127) | (value >= 128 ? 128 : 0));
    if (value < 128) break;
  }
  const start = raw.length - authenticator.length - length.length - 1;
  if (start <= 1 || raw[0] !== 1 || raw[start] !== 1
      || !bytesEqual(raw.subarray(start + 1, start + 1 + length.length), Uint8Array.from(length))
      || !bytesEqual(raw.subarray(start + 1 + length.length), authenticator)) {
    return undefined;
  }
  return raw.subarray(1, start);
}

function requireMalformed(encoded) {
  try {
    parseAccountAuthenticator(encoded);
  } catch {
    return;
  }
  throw new Error('Malformed authenticator was accepted');
}

async function checkRpcWitness(read, expected, signatureVerifier) {
  const [genesis, checkpoint, transaction] = await Promise.all([
    read('genesis'), read('witness-checkpoint'), read('witness-transaction'),
  ]);
  requireEqual(genesis.digest === expected.genesis && Number(genesis.sequenceNumber) === 0,
    'Genesis checkpoint did not match');
  requireEqual(Number(checkpoint.sequenceNumber) === expected.checkpoint
    && checkpoint.digest === expected.checkpointDigest
    && checkpoint.transactions.includes(expected.transaction), 'V1 checkpoint membership did not match');
  requireEqual(transaction.digest === expected.transaction && Number(transaction.checkpoint) === expected.checkpoint
    && transaction.effects.status.status === 'success', 'V1 transaction or effects did not match');
  requireEqual(transaction.transaction.data.sender === expected.sender, 'V1 sender did not match');
  const output = transaction.objectChanges.find((change) => change.type === 'created'
    && change.objectId === expected.output);
  requireEqual(output?.owner?.AddressOwner === expected.owner, 'Reported output owner did not match');

  const signatures = transaction.transaction.txSignatures;
  requireEqual(signatures.length === 1, 'Expected a self-funded V1 transaction');
  const authenticator = parseAccountAuthenticator(signatures[0]);
  requireEqual(authenticator.scheme === 'ML-DSA-65-V1' && authenticator.signature.length === 3309
    && authenticator.publicKey.length === 1952, 'Unexpected V1 layout');
  const raw = base64Bytes(transaction.rawTransaction);
  const intent = singleSignatureIntent(raw, authenticator.bytes);
  requireEqual(raw.length === expected.signedBytes && intent,
    'The RPC auth field does not match the signed BCS suffix');
  const rawHash = hex(new Uint8Array(await crypto.subtle.digest('SHA-256', raw)));
  requireEqual(rawHash === expected.signedHash, 'Signed BCS differs from the pinned witness');
  if (signatureVerifier !== undefined) {
    requireEqual(await signatureVerifier({
      genesis: genesis.digest, sender: expected.sender, transaction: transaction.digest,
      intent, authenticator: authenticator.bytes,
    }) === true, 'The V1 witness signature did not verify');
  }

  for (const vector of expected.classical) {
    const classic = parseAccountAuthenticator(vector.authenticator);
    requireEqual(classic.scheme === vector.scheme
      && bytesEqual(classic.publicKey, base64Bytes(vector.publicKey))
      && singleSignatureIntent(base64Bytes(vector.signed), classic.bytes), 'Classical fixture differs');
  }
  requireEqual(expected.classical.length === 3, 'Expected all three classical fixtures');
  const draftDiscriminator = new Uint8Array(authenticator.bytes);
  draftDiscriminator[0] = 0xff;
  requireMalformed(btoa(String.fromCharCode(...draftDiscriminator)));
  const wrongVersion = new Uint8Array(authenticator.bytes);
  wrongVersion[1] = 2;
  requireMalformed(btoa(String.fromCharCode(...wrongVersion)));
  requireMalformed(btoa(String.fromCharCode(...authenticator.bytes.subarray(0, -1))));
  requireMalformed(signatures[0].replace(/=+$/, ''));

  return {
    status: 'passed', genesis: genesis.digest, checkpoint: expected.checkpoint,
    checkpoint_digest: checkpoint.digest, transaction: transaction.digest,
    output: expected.output, owner: expected.owner, signed_bcs_sha256: rawHash,
    signed_bytes: raw.length, authenticator: authenticator.scheme,
    classical_fixtures: expected.classical.map((vector) => vector.scheme),
    malformed_controls: 4,
    ...(signatureVerifier === undefined ? {} : { v1_signature_verified: true }),
  };
}

/** Check a pinned witness against its RPC fields and signed byte layout. */
export function verifyRpcWitness(read, expected) {
  return checkRpcWitness(read, expected);
}

/** Require cryptographic verification in addition to the recorded witness checks. */
export async function verifyRpcWitnessSignature(read, expected, signatureVerifier) {
  requireEqual(typeof signatureVerifier === 'function', 'A V1 signature verifier is required');
  return checkRpcWitness(read, expected, signatureVerifier);
}
