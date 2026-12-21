// Test-only harness. The production coordinator source is inserted by the
// Rust fixture, in this private lexical scope. No native ops are exposed.
const run = async () => {
  const assert = (value, label) => { if (!value) throw new Error(label); };
  const equal = (actual, expected, label) => assert(actual === expected, label);
  const bytes = (...values) => new Uint8Array(values);
  let reads = 0, outstanding = 0, peak = 0, closes = 0, finishes = 0;
  let resolver;
  const receipts = [];
  const cancellations = [];
  let failCancellation = false;
  let failReceipt = false;
  const maps = [];
  const registrations = new WeakMap();
  // Observe the exact coordinator's two internal Maps, not a parallel model.
  class Map extends globalThis.Map {
    constructor() { super(); maps.push(this); }
  }
  class FinalizationRegistry {
    constructor(callback) { this.callback = callback; }
    register(target, held, token) {
      registrations.set(token, () => this.callback(held));
    }
    unregister(token) { return registrations.delete(token); }
  }
  const _addAbortAlgorithm = (signal, resource, callback) => {
    const listener = () => callback(resource, signal.reason);
    signal.addEventListener('abort', listener, {once: true});
    return () => signal.removeEventListener('abort', listener);
  };
  const __obscuraCore = {ops: {
    op_fetch_body_chunk(rid) {
      equal(rid, 42, "unexpected resource");
      reads++;
      peak = Math.max(peak, ++outstanding);
      assert(!resolver, "concurrent native read");
      return new Promise((resolve, reject) => {
        resolver = (value, error = false) => {
          resolver = undefined;
          outstanding--;
          if (error) reject(value); else resolve(value);
        };
      });
    },
    op_fetch_chunk_js_receipt(rid, sequence) {
      equal(rid, 42, "unexpected receipt resource");
      receipts.push(sequence);
      if (failReceipt) throw new Error("fixture observer unavailable");
    },
    op_fetch_chunk_cancel_receipt(rid, sequence, source) {
      equal(rid, 42, "unexpected cancellation resource");
      cancellations.push([sequence, source]);
      if (failCancellation) throw new Error("fixture cancellation observer unavailable");
    },
    op_try_close(rid) {
      equal(rid, 42, "unexpected close");
      closes++;
      if (resolver) resolver(new Error("closed"), true);
    },
  }};
  // SOURCE_INSERT
  const newBody = (sequence, signal = null) => _createChunkedFetchBody(42, signal, () => finishes++, sequence);
  const original = newBody(7);
  const slow = original.clone();
  const other = original.clone();
  const history = maps[0], cursors = maps[1];
  equal(reads, 0, "allocation or cloning initiated a read");
  await Promise.resolve();
  equal(reads, 0, "microtask initiated a read");
  equal(receipts.length, 0, "receipt before demand");
  const first = original.read(), concurrent = other.read();
  equal(reads, 1, "first demand did not coalesce");
  equal(outstanding, 1, "read not held");
  equal(receipts.length, 0, "receipt before result");
  resolver(bytes(1, 2));
  const a = await first, b = await concurrent;
  equal(receipts.length, 1, "duplicate or missing first receipt");
  equal(receipts[0], 7, "wrong stream sequence");
  a[0] = 99;
  equal(b[0], 1, "mutable clone alias");
  equal(history.size, 1, "stalled branch lost prefix");
  const second = original.read(), secondOther = other.read();
  equal(reads, 2, "second demand did not coalesce");
  resolver(bytes(3));
  equal((await second)[0], 3, "second chunk");
  equal((await secondOther)[0], 3, "second clone chunk");
  equal(history.size, 2, "stalled branch history");
  equal((await slow.read())[0], 1, "slow clone prefix");
  equal(history.size, 1, "old chunk not pruned");
  const finalizeSlow = registrations.get(slow);
  assert(finalizeSlow, "missing abandoned branch registration");
  finalizeSlow(); // Deterministic finalizer callback, not a forced-GC claim.
  equal(history.size, 0, "abandoned branch retained chunks");
  equal(cursors.size, 2, "abandoned cursor retained");
  other.cancel();
  equal(cursors.size, 1, "cancelled cursor retained");
  const last = original.read();
  equal(reads, 3, "terminal read missing");
  resolver(bytes());
  equal(await last, null, "clean EOF");
  equal(peak, 1, "peak native concurrency");
  equal(outstanding, 0, "pending native operation after EOF");
  equal(history.size, 0, "retained EOF history");
  equal(cursors.size, 0, "retained EOF branch");
  equal(finishes, 1, "EOF cleanup");
  equal(closes, 0, "native EOF owns close");
  const held = newBody();
  const heldClone = held.clone();
  const pending = held.read();
  equal(outstanding, 1, "held read missing");
  registrations.get(held)();
  equal(closes, 0, "remaining clone lost resource");
  registrations.get(heldClone)();
  equal(await pending, null, "abandoned read not released");
  equal(outstanding, 0, "abandoned native read leaked");
  equal(closes, 1, "last abandoned branch did not close exactly once");
  equal(finishes, 2, "abandonment cleanup");
  equal(maps[2].size, 0, "abandoned history");
  equal(maps[3].size, 0, "abandoned cursors");
  const rejected = newBody();
  const rejectionClone = rejected.clone();
  const pa = rejected.read().then(() => false, () => true);
  const pb = rejectionClone.read().then(() => false, () => true);
  resolver(new Error("fixture truncation"), true);
  assert(await pa && await pb, "failure was converted to EOF");
  equal(outstanding, 0, "error leaked read");
  equal(finishes, 3, "error cleanup");
  equal(receipts.length, 1, "unobserved or terminal branch emitted receipt");
  equal(maps[4].size, 0, "error retained history");
  equal(maps[5].size, 0, "error retained cursor");
  failReceipt = true;
  const observerFailure = newBody(8);
  const value = observerFailure.read();
  resolver(bytes(4));
  equal((await value)[0], 4, "observer failure altered response");
  equal(receipts.length, 2, "observer was not attempted");
  equal(receipts[1], 8, "wrong second sequence");
  observerFailure.cancel();
  const disabled = newBody();
  const disabledRead = disabled.read();
  resolver(bytes(5));
  equal((await disabledRead)[0], 5, "disabled observer altered response");
  disabled.cancel();
  equal(receipts.length, 2, "opt-out emitted a receipt");
  equal(JSON.stringify(cancellations), "[[8,2]]", "last branch or opt-out classification");
  const controller = new AbortController();
  const aborting = newBody(9, controller.signal);
  const abortingClone = aborting.clone();
  const abortRead = aborting.read().then(() => false, error => error === controller.signal.reason);
  const abortCloneRead = abortingClone.read().then(() => false, error => error === controller.signal.reason);
  failCancellation = true;
  controller.abort(new Error("fixture private reason"));
  assert(await abortRead && await abortCloneRead, "abort observer changed rejection");
  equal(JSON.stringify(cancellations), "[[8,2],[9,1]]", "signal classified more than once or as release");
  equal(outstanding, 0, "abort leaked read");
  equal(maps[10].size, 0, "abort retained history");
  equal(maps[11].size, 0, "abort retained cursor");
  const neverRead = newBody(10);
  neverRead.cancel();
  equal(JSON.stringify(cancellations), "[[8,2],[9,1],[10,2]]", "unread last release missing");
  equal(outstanding, 0, "unread cancellation initiated read");
  return {ok: true, reads, peak, closes, finishes, receipts: receipts.length, cancellations: cancellations.length};
};
run().then(
  result => { globalThis.__cgChunkFixture = result; },
  error => { globalThis.__cgChunkFixture = {error: String(error)}; }
);
