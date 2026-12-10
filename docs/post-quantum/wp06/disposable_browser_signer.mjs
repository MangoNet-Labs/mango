// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

import { addressBytes, digestBytes } from './verify_v1_wasm.mjs';

const maxU64 = (1n << 64n) - 1n;
const authenticatorLength = 5263;
const containerLength = 128;

function checkPassword(password) {
  if (!(password instanceof Uint8Array) || password.length < 12 || password.length > 1024) {
    throw new Error('Expected 12 to 1024 backup password bytes');
  }
}

function u64(value) {
  if (typeof value !== 'string' || !/^[1-9][0-9]{0,19}$/.test(value)) return undefined;
  const number = BigInt(value);
  if (number > maxU64) return undefined;
  const bytes = new Uint8Array(8);
  new DataView(bytes.buffer).setBigUint64(0, number, true);
  return bytes;
}

function encodeBase64(bytes) {
  return btoa(String.fromCharCode(...bytes));
}

export function createDisposableBrowserSigner(wasmBytes) {
  return openSigningSession(wasmBytes);
}

export function restoreDisposableBrowserSigner(wasmBytes, container, expectedAddress, password) {
  return openSigningSession(wasmBytes, { container, expectedAddress, password });
}

async function openSigningSession(wasmBytes, recovery) {
  const { instance } = await WebAssembly.instantiate(wasmBytes);
  const {
    memory, witness_request_ptr: requestPointer, create_disposable_account: create,
    prepare_disposable_transfer: prepare, sign_disposable_transfer: sign,
    discard_disposable_account: discard, backup_disposable_account: backup,
    restore_disposable_account: restore,
  } = instance.exports;
  if (!(memory instanceof WebAssembly.Memory)
      || [requestPointer, create, prepare, sign, discard].some(fn => typeof fn !== 'function')) {
    throw new Error('Expected the opt-in local browser signer module');
  }

  function buffer(length) {
    const pointer = requestPointer();
    return new Uint8Array(memory.buffer, pointer, length);
  }

  function withEntropy(action, length) {
    const entropy = crypto.getRandomValues(new Uint8Array(32));
    try {
      buffer(32).set(entropy);
      if (action() !== length) throw new Error('The disposable signing operation failed');
      return buffer(length).slice();
    } finally {
      entropy.fill(0);
      buffer(32).fill(0);
    }
  }

  function restoredAddress({ container, expectedAddress, password }) {
    if (typeof restore !== 'function') throw new Error('Expected the opt-in encrypted backup module');
    checkPassword(password);
    const expected = addressBytes(expectedAddress);
    if (!expected || !(container instanceof Uint8Array) || container.length !== containerLength) {
      throw new Error('Expected a native V1 backup and its recorded public address');
    }
    const length = 32 + containerLength + password.length;
    const request = buffer(length);
    request.set(expected);
    request.set(container, 32);
    request.set(password, 32 + containerLength);
    try {
      if (restore(length) !== 32) throw new Error('The V1 backup could not be authenticated for this address');
      return buffer(32).slice();
    } finally {
      buffer(length).fill(0);
    }
  }

  const addressBytesView = recovery ? restoredAddress(recovery) : withEntropy(create, 32);
  const address = '0x' + Array.from(addressBytesView, byte => byte.toString(16).padStart(2, '0')).join('');
  let transaction;
  let closed = false;

  return {
    address,
    exportEncryptedBackup(password) {
      if (closed || transaction !== undefined || typeof backup !== 'function') {
        throw new Error('Encrypted backup requires an unused opt-in browser account');
      }
      checkPassword(password);
      const saltAndNonce = crypto.getRandomValues(new Uint8Array(28));
      const length = saltAndNonce.length + password.length;
      try {
        buffer(length).set(saltAndNonce);
        buffer(length).set(password, saltAndNonce.length);
        if (backup(length) !== containerLength) throw new Error('The disposable account backup failed');
        return buffer(containerLength).slice();
      } finally {
        buffer(Math.max(length, containerLength)).fill(0);
      }
    },
    prepareLocalTransfer(plan, trustedGenesis) {
      if (closed) throw new Error('The disposable browser account has been consumed');
      transaction = undefined;
      prepare(0);
      const genesis = digestBytes(trustedGenesis);
      if (!genesis || plan.genesis !== trustedGenesis || plan.protocol !== 5 || plan.sender !== address) {
        throw new Error('The transfer is outside the pinned local V1 account or network');
      }
      const fields = [
        genesis, addressBytes(plan.recipient), addressBytes(plan.gas_coin?.id),
        u64(plan.gas_coin?.version), digestBytes(plan.gas_coin?.digest),
        u64(plan.amount), u64(plan.gas_price), u64(plan.gas_budget),
      ];
      if (fields.some(value => value === undefined)) throw new Error('Malformed local transfer fields');
      const request = buffer(160);
      let offset = 0;
      for (const field of fields) {
        request.set(field, offset);
        offset += field.length;
      }
      const length = prepare(offset);
      if (length !== 217 || encodeBase64(buffer(length)) !== plan.transaction_data) {
        prepare(0);
        throw new Error('The displayed transfer does not match the canonical transaction bytes');
      }
      transaction = plan.transaction_data;
    },
    confirmLocalTransfer() {
      if (closed || transaction === undefined) throw new Error('No prepared local transfer to confirm');
      closed = true;
      try {
        return { transaction_data: transaction, authenticator: encodeBase64(withEntropy(sign, authenticatorLength)) };
      } finally {
        transaction = undefined;
        discard();
      }
    },
    discard() {
      closed = true;
      transaction = undefined;
      discard();
    },
  };
}
