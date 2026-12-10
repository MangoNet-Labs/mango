// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

const base58 = '123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz';
const authenticatorBytes = 5263;
const maxIntentBytes = 128 * 1024;

export function digestBytes(value) {
  if (typeof value !== 'string' || value.length < 32 || value.length > 44) return undefined;
  let number = 0n;
  let leadingZeros = 0;
  while (value[leadingZeros] === '1') leadingZeros += 1;
  for (const character of value) {
    const digit = base58.indexOf(character);
    if (digit < 0) return undefined;
    number = number * 58n + BigInt(digit);
  }
  const bytes = new Uint8Array(32);
  let cursor = bytes.length;
  while (number !== 0n && cursor > 0) {
    bytes[--cursor] = Number(number & 255n);
    number >>= 8n;
  }
  return number === 0n && cursor === leadingZeros ? bytes : undefined;
}

export function addressBytes(value) {
  if (typeof value !== 'string' || !/^0x[0-9a-f]{64}$/.test(value)) return undefined;
  return Uint8Array.from(value.slice(2).match(/../g), (byte) => parseInt(byte, 16));
}

/** Create a read-only verifier for the local V1 witness transcript. */
export async function createV1WitnessSignatureVerifier(wasmBytes) {
  const { instance } = await WebAssembly.instantiate(wasmBytes);
  const { memory, witness_request_ptr: requestPointer, witness_request_capacity: requestCapacity,
    verify_mango_v1_witness: verify } = instance.exports;
  const capacity = 96 + authenticatorBytes + maxIntentBytes;
  if (!(memory instanceof WebAssembly.Memory) || typeof requestPointer !== 'function'
      || typeof requestCapacity !== 'function' || requestCapacity() !== capacity
      || typeof verify !== 'function') {
    throw new Error('Invalid Mango witness WebAssembly module');
  }

  return ({ genesis, sender, transaction, intent, authenticator }) => {
    const genesisBytes = digestBytes(genesis);
    const senderBytes = addressBytes(sender);
    const transactionBytes = digestBytes(transaction);
    if (!genesisBytes || !senderBytes || !transactionBytes
        || !(intent instanceof Uint8Array) || intent.length < 5 || intent.length > maxIntentBytes
        || !(authenticator instanceof Uint8Array) || authenticator.length !== authenticatorBytes) {
      return false;
    }
    const pointer = requestPointer();
    const request = new Uint8Array(memory.buffer, pointer, capacity);
    let offset = 0;
    for (const field of [genesisBytes, senderBytes, transactionBytes, authenticator, intent]) {
      request.set(field, offset);
      offset += field.length;
    }
    return verify(offset) === 1;
  };
}
