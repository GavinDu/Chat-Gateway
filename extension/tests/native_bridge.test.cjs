const test = require("node:test");
const assert = require("node:assert/strict");
const vm = require("node:vm");
const fs = require("node:fs");
const path = require("node:path");
const source = fs.readFileSync(path.join(__dirname,"../native_bridge.js"),"utf8");
const tick = () => new Promise(resolve => setImmediate(resolve));
function event() {
  const listeners = [];
  return {addListener: fn => listeners.push(fn), fire: (...args) => listeners.forEach(fn => fn(...args))};
}
async function fixture(granted = true, unavailableAttempts = 0, initiallyDisabled = false, partitionCounts = null, providerPermission = true) {
  const removed = event(), added = event(), alarms = event(), storageChanged = event();
  let incoming, disconnect;
  const sent = [], saved = initiallyDisabled ? {nativeBridgeDisabled:true} : {}, calls = {connect:0,reload:0,clear:0};
  function newPort() {
    incoming=event(); disconnect=event();
    const close=disconnect;
    return {onMessage:incoming,onDisconnect:close,postMessage:value=>sent.push(JSON.parse(JSON.stringify(value))),disconnect:()=>close.fire()};
  }
  const tasks = new Map();
  const sandbox = {
    randomHex: () => "a".repeat(32), PROVIDERS:{chatgpt:[],metaai:[]},
    providerTasks:tasks,pendingConsentMutations:0,scheduledProviderRefresh:null,connectionPoll:null,
    relayDiagnostics:async()=>({ok:true, extension:{connected:true,connection_mode:"local",linked_providers:["chatgpt"],provider_sync:{chatgpt:{state:"uploaded",issue:"secret-token",stale:false,partition_counts:partitionCounts}},permissions:{providers:{chatgpt:providerPermission}}},gateway:{providers:[{provider:"chatgpt",enabled:true,linked:true,authentication:"verified",availability:"ready",token:"SECRET",url:"https://private.invalid"}]}}),
    chrome:{
      permissions:{contains:async()=>granted,onAdded:added,onRemoved:removed},
      runtime:{connectNative:()=>{calls.connect++;if(calls.connect <= unavailableAttempts) throw new Error("host missing");return newPort();},getManifest:()=>({version:"0.3.0"}),reload:()=>calls.reload++,onStartup:event(),onInstalled:event()},
      storage:{onChanged:storageChanged,local:{get:async()=>({...saved}),set:async obj=>Object.assign(saved,obj),remove:async key=>delete saved[key]}},
      alarms:{create:async()=>{},clear:async()=>{calls.clear++;},onAlarm:alarms}
    }
  };
  vm.runInNewContext(fs.readFileSync(path.join(__dirname,"../native_account_diagnostics.js"),"utf8"),sandbox);
  sandbox.nativeChatgptAccountDiagnostic=async lease=>{calls.account=(calls.account||0)+1;return await lease()?{provider:"chatgpt",context:"chrome_native_diagnostic",authentication:"verified",reason:"bearer_account_confirmed",http_status:200,auth_mode:"bearer",checked_at:new Date().toISOString(),exported_snapshot_verified:false,token:"SECRET"}:null;};
  vm.runInNewContext(fs.readFileSync(path.join(__dirname,"../native_metaai_diagnostics.js"),"utf8"),sandbox);
  sandbox.nativeMetaaiDiagnostic=async(mode,lease)=>{calls.metaai=[...(calls.metaai||[]),mode];if(!await lease())return null;return mode==="account"?{provider:"metaai",context:"chrome_native_diagnostic",mode,outcome:"verified",reason:"first_party_viewer_flags",flags:"SECRET"}:{provider:"metaai",context:"chrome_native_diagnostic",mode,outcome:"observed",reason:"graphql_observed",records:[{transport:"fetch",status:403,headers:["accept","SECRET VALUE"],body:"SECRET"}]};};
  vm.runInNewContext(source,sandbox);
  await tick();
  async function send(command,id="b".repeat(32),extra={}) {
    incoming.fire({v:1,id,command,...extra}); await tick();
    return sent.at(-1);
  }
  return {send,sent,saved,calls,tasks,setPaused(value){const oldValue=saved.nativeBridgeDisabled;saved.nativeBridgeDisabled=value;storageChanged.fire({nativeBridgeDisabled:{oldValue,newValue:value}},"local");},foreignStorageChange(value){storageChanged.fire({nativeBridgeDisabled:{newValue:value}},"sync");},disable(){granted=false;removed.fire({permissions:["nativeMessaging"]});},alarm(){alarms.fire({name:"native-bridge-reconnect"});},reconnect(){disconnect?.fire();alarms.fire({name:"native-bridge-reconnect"});}};
}
test("permission absent: no host connect",async()=>{
  const f=await fixture(false); assert.equal(f.calls.connect,0);
});
test("diagnostic projection drops unknown values and credentials",async()=>{
  const f=await fixture();
  const r=await f.send("diagnostics");
  assert.equal(r.ok,true); assert.equal(r.result.providers[0].authentication,"verified");
  assert.equal(r.result.providers[0].sync_issue,"unknown");
  assert.equal(r.result.providers[1].saved_session,null);
  assert.doesNotMatch(JSON.stringify(r),/SECRET|secret-token|private.invalid/);
});
test("unknown and malformed commands never reload",async()=>{
  const f=await fixture();
  assert.equal((await f.send("arbitrary_shell")).error,"unsupported_command");
  await f.send("reload_extension","invalid");
  await f.send("reload_extension","b".repeat(32),{payload:"bad"});
  assert.equal(f.sent.length,1); assert.equal(f.calls.reload,0);
});
test("reload requires acknowledgement and matching commit; active tasks block",async()=>{
  const f=await fixture();
  assert.equal((await f.send("reload_commit")).ok,false);
  f.tasks.set("chatgpt",true);
  assert.equal((await f.send("reload_extension")).error,"busy");
  f.tasks.clear();
  assert.equal((await f.send("reload_extension")).result.stage,"accepted");
  assert.equal(f.calls.reload,0);
  assert.equal((await f.send("reload_extension")).error,"busy");
  await f.send("reload_commit");
  assert.equal(f.calls.reload,1);
  assert.equal(f.saved.nativeBridgeReloadReceipt,"b".repeat(32));
  await f.send("reload_commit"); assert.equal(f.calls.reload,1);
});
test("disconnect and permission removal fence stale commands",async()=>{
  const f=await fixture(); await f.send("reload_extension");
  f.disable(); await f.send("reload_commit");
  assert.equal(f.calls.reload,0);
  f.reconnect(); await tick(); assert.equal(f.calls.connect,1);
});

test("missing host retries on alarm without opening duplicate native ports",async()=>{
  const f=await fixture(true,1);
  assert.equal(f.calls.connect,1);
  f.alarm(); f.alarm(); f.alarm(); await tick();
  assert.equal(f.calls.connect,2);
  assert.equal((await f.send("ping")).ok,true);
  f.alarm(); await tick(); assert.equal(f.calls.connect,2);
});
test("host disconnect invalidates prepared reload and reconnects",async()=>{
  const f=await fixture();
  assert.equal((await f.send("reload_extension")).result.stage,"accepted");
  f.reconnect(); await tick(); assert.equal(f.calls.connect,2);
  assert.equal((await f.send("reload_commit")).error,"reload_not_prepared");
  assert.equal(f.calls.reload,0);
});

test("manifest grants native messaging at installation, not optional runtime",()=>{
  const manifest=JSON.parse(fs.readFileSync(path.join(__dirname,"../manifest.json"),"utf8"));
  assert.ok(manifest.permissions.includes("nativeMessaging"));
  assert.ok(!manifest.optional_permissions?.includes("nativeMessaging"));
  assert.ok(manifest.optional_host_permissions.includes("https://chatgpt.com/*"));
});
test("fresh installation starts automatically; persisted pause prevents startup and retry",async()=>{
  const fresh=await fixture();
  assert.equal(fresh.calls.connect,1);
  assert.equal((await fresh.send("ping")).ok,true);
  const paused=await fixture(true,0,true);
  assert.equal(paused.calls.connect,0);
  paused.alarm(); await tick(); assert.equal(paused.calls.connect,0);
  paused.setPaused(false); await tick(); assert.equal(paused.calls.connect,1);
});
test("local bridge pause invalidates pending reload and clears alarm without removing Chrome permission",async()=>{
  const f=await fixture();
  assert.equal((await f.send("reload_extension")).result.stage,"accepted");
  f.setPaused(true); await tick();
  await f.send("reload_commit");
  assert.equal(f.calls.reload,0);
  assert.ok(f.calls.clear>0);
  f.alarm(); await tick(); assert.equal(f.calls.connect,1);
  f.setPaused(false); await tick(); assert.equal(f.calls.connect,2);
  assert.equal((await f.send("reload_commit")).error,"reload_not_prepared");
  assert.equal((await f.send("ping")).ok,true);
});
test("options uses storage preference instead of permission prompts",()=>{
  const options=fs.readFileSync(path.join(__dirname,"../native_options.js"),"utf8");
  assert.doesNotMatch(options,/permissions\.(request|remove)\(/);
  assert.match(options,/nativeBridgeDisabled/);
});

test("storage event mock delivers Chrome's changes and areaName arguments",()=>{
  const changed=event();
  const args=[];
  changed.addListener((changes,areaName)=>args.push([changes,areaName]));
  changed.fire({nativeBridgeDisabled:{newValue:true}},"local");
  assert.deepEqual(args,[[{nativeBridgeDisabled:{newValue:true}},"local"]]);
});
test("storage changes outside the local area do not pause the bridge",async()=>{
  const f=await fixture();
  f.foreignStorageChange(true); await tick();
  assert.equal(f.calls.clear,0);
  assert.equal(f.calls.connect,1);
  assert.equal((await f.send("ping")).ok,true);
});

test("native diagnostics project only bounded ChatGPT partition counts",async()=>{
  const counts={unpartitioned:3,current_site:1,current_cross_site_ancestor:0,current_ancestor_unspecified:0,foreign_site:2,unknown:0,limited:false,privateUrl:"https://private.invalid",cookie:"SECRET"};
  const f=await fixture(true,0,false,counts);
  const r=await f.send("diagnostics");
  const c=r.result.providers[0].partition_counts;
  assert.equal(c.current_site,1);assert.equal(c.foreign_site,2);assert.equal(c.unpartitioned,3);
  assert.equal(Object.keys(c).length,7);assert.equal(r.result.providers[1].partition_counts,null);
  assert.doesNotMatch(JSON.stringify(r),/SECRET|private.invalid/);
  for(const bad of ["SECRET",{...counts,current_site:"SECRET"},{...counts,current_site:-1},{...counts,current_site:513},{...counts,current_site:0.5},{...counts,foreign_site:512}]){
    const invalid=await fixture(true,0,false,bad);
    assert.equal((await invalid.send("diagnostics")).result.providers[0].partition_counts,null);
  }
});

test("native partition counts are hidden after provider permission is revoked",async()=>{
  const counts={unpartitioned:1,current_site:0,current_cross_site_ancestor:0,current_ancestor_unspecified:0,foreign_site:1,unknown:0,limited:false};
  const f=await fixture(true,0,false,counts,false);
  assert.equal((await f.send("diagnostics")).result.providers[0].partition_counts,null);
});

test("fixed native account command projects evidence, rejects arguments and refuses busy work",async()=>{
  const f=await fixture();const r=await f.send("chatgpt_account");assert.equal(r.ok,true);assert.equal(r.result.reason,"bearer_account_confirmed");assert.equal(r.result.auth_mode,"bearer");assert.doesNotMatch(JSON.stringify(r),/SECRET|checked_at/);
  assert.equal(f.calls.account,1);f.tasks.set("chatgpt",true);assert.equal((await f.send("chatgpt_account")).error,"busy");assert.equal(f.calls.account,1);
  const count=f.sent.length;await f.send("chatgpt_account","b".repeat(32),{args:["private"]});assert.equal(f.sent.length,count);
});

test("fixed Meta AI commands project only verdicts, header names and statuses",async()=>{
  const f=await fixture();
  const account=await f.send("metaai_account");
  assert.equal(account.ok,true);assert.equal(account.result.outcome,"verified");assert.equal(account.result.mode,"account");
  const graphql=await f.send("metaai_graphql_headers","c".repeat(32));
  assert.equal(graphql.ok,true);assert.deepEqual(JSON.parse(JSON.stringify(graphql.result.records)),[{transport:"fetch",status:403,headers:["accept"]}]);
  assert.doesNotMatch(JSON.stringify([account,graphql]),/SECRET/);
  assert.deepEqual(f.calls.metaai,["account","graphql_headers"]);
  f.tasks.set("metaai",true);assert.equal((await f.send("metaai_account","d".repeat(32))).error,"busy");
  assert.equal(f.calls.metaai.length,2);
  const count=f.sent.length;await f.send("metaai_graphql_headers","e".repeat(32),{args:["private"]});assert.equal(f.sent.length,count);
});
