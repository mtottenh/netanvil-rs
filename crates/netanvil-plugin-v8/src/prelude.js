// Runs once in every new context, before the plugin's script.
(function () {
  "use strict";

  // The memory of these is not covered by the limits.
  delete globalThis.WebAssembly;
  delete globalThis.SharedArrayBuffer;
  delete globalThis.Atomics;

  // Resizable buffers get their memory from the system directly.
  const { construct } = Reflect;
  const NativeArrayBuffer = ArrayBuffer;
  const NativeUint8Array = Uint8Array;
  const FixedArrayBuffer = new Proxy(NativeArrayBuffer, {
    construct(target, args, newTarget) {
      if (args[1] !== undefined) {
        throw new RangeError("resizable ArrayBuffers are not available");
      }
      return construct(target, [args[0]], newTarget);
    },
  });
  NativeArrayBuffer.prototype.constructor = FixedArrayBuffer;
  globalThis.ArrayBuffer = FixedArrayBuffer;

  // How the host calls the script. The objects are reused, so that calls
  // leave little garbage behind.
  const context = {};
  const result = {};
  return [
    function (targets) {
      if (typeof generate !== "function") {
        throw new TypeError("the script must define generate(ctx)");
      }
      if (typeof init !== "undefined") init(targets);
      if (typeof on_response === "undefined") return null;
      if (typeof response_config === "undefined") return undefined;
      return response_config();
    },
    function (request_id, core_id, is_sampled, session_id) {
      context.request_id = request_id;
      context.core_id = core_id;
      context.is_sampled = is_sampled;
      context.session_id = session_id;
      return generate(context);
    },
    function (request_id, status, latency_ms, bytes_sent, response_size, error, headers, body) {
      result.request_id = request_id;
      result.status = status;
      result.latency_ms = latency_ms;
      result.bytes_sent = bytes_sent;
      result.response_size = response_size;
      result.error = error;
      result.headers = headers;
      result.body = body;
      on_response(result);
    },
    function (targets) {
      if (typeof update_targets === "undefined") return false;
      update_targets(targets);
      return true;
    },
    // For the next body. Throws if there is no memory, unlike the functions of
    // V8 for the host. The last body goes first, so that two need not fit.
    function (length) {
      result.body = undefined;
      return new NativeUint8Array(length);
    },
  ];
})();
