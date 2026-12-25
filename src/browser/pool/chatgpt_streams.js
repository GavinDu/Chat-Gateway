// Preloaded only for the ChatGPT, Qwen and Lumo adapters, before author scripts. At
// runtime the exact HTTPS origin and pinned Obscura fallback shape are also
// checked.
// Never use this compatibility shim to bypass authentication, origin policy,
// request pacing, or the prompt-bound submission guard.
// The pinned embedded stream shim never calls underlyingSource.pull().
// ChatGPT's lazy response readers need it, and Qwen re-wraps its completion
// stream in a pull-based ReadableStream after peeking at the first event
// (#2144). Signed-in Lumo wraps its resumable completion body the same way,
// and without pull() its answer never arrives (#2176). Keep this
// compatibility hook confined to the known shim and those three origins;
// native browser streams are untouched.
(() => {
  // A non-default HTTPS port is a different origin, even on the same host.
  // Browsers normalize :443 to an empty port; tolerate explicit 443 in shims.
  if (typeof location === 'undefined' || location.protocol !== 'https:' ||
      !(['chatgpt.com', 'www.chatgpt.com'].includes(location.hostname) ||
        location.hostname === 'chat.qwen.ai' || location.hostname === 'lumo.proton.me') ||
      !['', '443'].includes(String(location.port || ''))) return;
  const NativeStream = globalThis.ReadableStream;
  if (typeof NativeStream !== 'function' || NativeStream.__chatGatewayPullCompat) return;
  let probe;
  try { probe = new NativeStream({start(controller) { controller.close(); }}); }
  catch (_) { return; }
  if (!Array.isArray(probe._reads) || !Array.isArray(probe._queue) ||
      !probe._source || typeof NativeStream.prototype.getReader !== 'function') return;
  const nativeGetReader = NativeStream.prototype.getReader;
  class PullReadableStream extends NativeStream {
    constructor(source = {}, strategy = {}) {
      source ??= {};
      strategy ??= {};
      const requestedWatermark = strategy.highWaterMark;
      const highWaterMark = requestedWatermark === undefined
        ? (source.type === 'bytes' ? 0 : 1) : Number(requestedWatermark);
      if (!Number.isFinite(highWaterMark) || highWaterMark < 0) throw new RangeError('Invalid highWaterMark');
      const size = strategy.size;
      if (size !== undefined && typeof size !== 'function') throw new TypeError('Invalid stream size algorithm');
      const queuedSizes = [];
      let queuedSize = 0;
      let failed = false;
      let stream;
      let controller;
      let started = false;
      let terminal = false;
      let pulling = false;
      let again = false;
      const kick = () => {
        if (!stream || !started || terminal || stream._state !== 'readable' || typeof source.pull !== 'function') return;
        // Normal streams prefill their queue after start, before a reader is
        // attached. Demand-only pulling can strand startup handshakes.
        if (!stream._reads.length && highWaterMark <= queuedSize) return;
        if (pulling) { again = true; return; }
        pulling = true;
        Promise.resolve().then(() => { if (!terminal) return source.pull.call(source, controller); }).then(() => {
          pulling = false;
          if (again) { again = false; kick(); }
        }, error => {
          pulling = false;
          // A late rejected pull must never poison a stream that already
          // delivered its final queued chunk and closed, or was cancelled.
          // The pinned fallback error() would otherwise erase that chunk.
          if (terminal) { again = false; return; }
          controller.error(error);
        });
      };
      super({
        start(nativeController) {
          controller = {
            enqueue(value) {
              if (terminal) return nativeController.enqueue(value);
              if (!stream?._reads.length) {
                let amount;
                try {
                  amount = size === undefined ? 1 : Number(size(value));
                  if (!Number.isFinite(amount) || amount < 0) throw new RangeError('Invalid chunk size');
                } catch (error) { controller.error(error); throw error; }
                queuedSizes.push(amount);
                queuedSize += amount;
              }
              nativeController.enqueue(value);
              kick();
            },
            close() { terminal = true; nativeController.close(); },
            error(reason) { terminal = true; failed = true; queuedSizes.length = 0; queuedSize = 0; nativeController.error(reason); },
            get desiredSize() {
              if (failed || stream?._state === 'errored') return null;
              if (stream?._state === 'closed' || (terminal && !queuedSizes.length)) return 0;
              return highWaterMark - queuedSize;
            }
          };
          // The pinned fallback forwards rejected start promises into its
          // native error(), which can destroy a final queued chunk even after
          // close() requested termination. Ignore only *late* start failures
          // when the source already closed or the reader cancelled.
          let startResult;
          try {
            startResult = source.start?.call(source, controller);
          } catch (error) {
            if (!terminal) throw error;
          }
          return Promise.resolve(startResult).then(
            () => { started = true; kick(); },
            error => { if (!terminal) throw error; }
          );
        },
        cancel(reason) { terminal = true; queuedSizes.length = 0; queuedSize = 0; return source.cancel?.call(source, reason); }
      }, strategy);
      stream = this;
      this._pullIfNeeded = kick;
      this._dequeued = () => { if (queuedSizes.length) queuedSize = Math.max(0, queuedSize - queuedSizes.shift()); };
    }
    getReader(...args) {
      const reader = nativeGetReader.apply(this, args);
      const nativeRead = reader.read.bind(reader);
      // Preserve a delegated reader's arguments (e.g. a byte/BYOB view).
      // The pinned fallback may ignore them; silently dropping is incorrect.
      reader.read = (...args) => {
        const queued = this._queue.length > 0;
        const pending = nativeRead(...args);
        if (queued) {
          // A delegated read can reject without consuming its queued chunk
          // (e.g. an invalid BYOB view). Releasing backpressure before a
          // fulfilled read would permit an extra pull while the queue is full.
          Promise.resolve(pending).then(
            result => {
              if (result && result.done === false) {
                this._dequeued();
                this._pullIfNeeded();
              }
            },
            () => {} // Retain queue credit and the original rejection.
          );
        } else {
          // An empty queue's pending read still needs an immediate pull.
          this._pullIfNeeded();
        }
        return pending;
      };
      return reader;
    }
  }
  Object.defineProperty(PullReadableStream, 'name', {value: 'ReadableStream'});
  Object.defineProperty(PullReadableStream, '__chatGatewayPullCompat', {value: true});
  globalThis.ReadableStream = PullReadableStream;

  // The pinned Response getter rejects once its reader is acquired. Recover
  // only an identical stream previously returned by the original getter for
  // this response. Never create a stream, reset consumption, or replay bytes.
  const ResponseCtor = globalThis.Response;
  const proto = ResponseCtor?.prototype;
  const descriptor = proto && Object.getOwnPropertyDescriptor(proto, 'body');
  if (!descriptor?.get || !descriptor.configurable || descriptor.get.__cgChatGPTBody) return;
  let responseProbe;
  try { responseProbe = new ResponseCtor(''); } catch (_) { return; }
  const pinnedResponse = value => Object.hasOwn(value, '_bodyBytes') &&
    Object.hasOwn(value, '_bodyStream') && Object.hasOwn(value, '_bodyUsed') &&
    Object.hasOwn(value, '_bodyNull');
  if (!pinnedResponse(responseProbe)) return;
  // The exact pinned implementation marks both reader acquisition and
  // text/json/arrayBuffer/blob consumption with the same _bodyUsed flag.
  // Only reader-path consumption may recover a previously observed stream:
  // a prior body getter followed by text() can otherwise expose queued bytes
  // a second time. Keep the original getter's rejection for that case.
  const consume = Object.getOwnPropertyDescriptor(proto, '_consumeBody');
  const clone = Object.getOwnPropertyDescriptor(proto, 'clone');
  if (typeof consume?.value !== 'function' || !consume.configurable ||
      typeof clone?.value !== 'function' || !clone.configurable) return;
  const observed = new WeakMap();
  const consumedByMethod = new WeakSet();
  Object.defineProperty(proto, '_consumeBody', {
    ...consume,
    value: function _consumeBody(...args) {
      const track = observed.has(this) && this._bodyUsed === false;
      try {
        return consume.value.apply(this, args);
      } finally {
        if (track && this._bodyUsed === true) consumedByMethod.add(this);
      }
    }
  });
  // The pinned clone implementation omits the unusable-body check and can
  // copy already-consumed bytes. Delegate all fresh and non-pinned receivers.
  Object.defineProperty(proto, 'clone', {
    ...clone,
    value: function cloneResponse(...args) {
      if (Object.prototype.isPrototypeOf.call(proto, this) &&
          pinnedResponse(this) &&
          (this._bodyUsed === true || this._bodyStream?.locked === true)) {
        throw new TypeError('Body is already consumed');
      }
      return clone.value.apply(this, args);
    }
  });
  const get = function body() {
    try {
      const stream = descriptor.get.call(this);
      if (stream && Object.prototype.isPrototypeOf.call(proto, this) &&
          pinnedResponse(this) && this._bodyStream === stream) {
        observed.set(this, stream);
      }
      return stream;
    } catch (error) {
      const stream = observed.get(this);
      if (stream && !consumedByMethod.has(this) &&
          this._bodyUsed === true && this._bodyNull === false &&
          this._bodyStream === stream) return stream;
      throw error;
    }
  };
  Object.defineProperty(get, '__cgChatGPTBody', {value: true});
  Object.defineProperty(proto, 'body', {...descriptor, get});
})();
