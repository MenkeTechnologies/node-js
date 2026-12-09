// events.once(emitter, name[, options]) is node's async function: it installs
// a real `once` listener (and an `error` listener on an EventEmitter), so
// listenerCount sees both; an `error` first rejects it; options.signal aborts
// it (or rejects up front when already aborted); a non-object options is
// ERR_INVALID_ARG_TYPE; an EventTarget resolves with the Event. Being an async
// function returning a promise, it settles two ticks after the event.
const { EventEmitter, once } = require("events");
(async () => {
  const e = new EventEmitter();
  const p = once(e, 'go');
  console.log('listeners', e.listenerCount('go'), e.listenerCount('error'), p instanceof Promise);
  e.emit('go', 1, 'two');
  console.log('after emit', e.listenerCount('go'), e.listenerCount('error'));
  console.log(await p);
  const p2 = once(e, 'go');
  e.emit('error', new Error('boom'));
  try { await p2; } catch (err) { console.log('rejected', err.message, e.listenerCount('go')); }
  const ac = new AbortController();
  const p3 = once(e, 'never', { signal: ac.signal });
  ac.abort();
  try { await p3; } catch (err) { console.log(err.name, err.code, err.message, e.listenerCount('never')); }
  try { await once(e, 'x', { signal: AbortSignal.abort() }); } catch (err) { console.log('pre', err.name); }
  try { await once(e, 'x', 5); } catch (err) { console.log(err.code, err.message); }
  const et = new EventTarget();
  const p4 = once(et, 'ping');
  et.dispatchEvent(new Event('ping'));
  const [ev] = await p4; console.log(ev.type, ev instanceof Event);
  const pe = once(e, 'error'); e.emit('error', 'raw'); console.log('err as event', await pe);
  const order = [];
  once(e, 'z').then(() => order.push('once'));
  e.emit('z');
  Promise.resolve().then(() => order.push('m1')).then(() => order.push('m2')).then(() => order.push('m3')).then(() => order.push('m4'));
  await new Promise(r => setTimeout(r, 1));
  console.log(order.join(','));
})();
