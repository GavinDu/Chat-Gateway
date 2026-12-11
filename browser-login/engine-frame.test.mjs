import assert from 'node:assert/strict';
import { EventEmitter } from 'node:events';
import test from 'node:test';
import { LoginEngine } from './engine.mjs';

async function setup() {
  const events = [];
  const engine = new LoginEngine(event => events.push(event));
  const page = new EventEmitter();
  const mainFrame = {};
  page.mainFrame = () => mainFrame;
  page.isClosed = () => false;
  const cdp = new EventEmitter();
  let screenshot;
  cdp.send = async command => {
    if (command !== 'Page.captureScreenshot') return;
    return new Promise(resolve => { screenshot = resolve; });
  };
  engine.context = { newCDPSession: async () => cdp };
  const entry = await engine.register(page);
  engine.activeId = entry.id;
  return { engine, page, entry, cdp, events, finish: data => screenshot({data}) };
}

test('a committed document gets a picture even while the screencast is quiet', async () => {
  const { engine, page, entry, cdp, events, finish } = await setup();
  cdp.emit('Page.screencastFrame', {data:'blank'});
  page.emit('framenavigated', page.mainFrame());
  const refresh = engine.captureInitialFrame(entry);
  finish('committed');
  await refresh;
  assert.deepEqual(events.map(({type,pageId,data}) => ({type,pageId,data})), [
    {type:'frame',pageId:entry.id,data:'blank'},
    {type:'frame',pageId:entry.id,data:'committed'}
  ]);
});

test('a newer screencast frame supersedes the pending initial picture', async () => {
  const { engine, entry, cdp, events, finish } = await setup();
  const refresh = engine.captureInitialFrame(entry);
  cdp.emit('Page.screencastFrame', {data:'live'});
  finish('older');
  await refresh;
  assert.deepEqual(events.map(event => event.data), ['live']);
});

test('a pending initial picture is discarded across main-frame navigation', async () => {
  const { engine, page, entry, events, finish } = await setup();
  const refresh = engine.captureInitialFrame(entry);
  page.emit('framenavigated', page.mainFrame());
  finish('previous-document');
  await refresh;
  assert.deepEqual(events, []);
});
