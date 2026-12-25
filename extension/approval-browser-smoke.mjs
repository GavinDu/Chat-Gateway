// Real Chromium extension + real gateway approval. Fresh profile, no provider credentials.
import {chromium} from 'playwright';
import assert from 'node:assert/strict';
import {spawn} from 'node:child_process';
import {mkdtemp,cp,readFile,writeFile,rm} from 'node:fs/promises';
import {resolve,dirname,join} from 'node:path';
import {fileURLToPath} from 'node:url';
import {randomBytes} from 'node:crypto';
import net from 'node:net';
const root=dirname(fileURLToPath(import.meta.url));
const temp=await mkdtemp('/tmp/cg-extension-approval-');
const binary=resolve(process.argv[2]);
const server=net.createServer();await new Promise(r=>server.listen(0,'127.0.0.1',r));
const port=server.address().port;await new Promise(r=>server.close(r));
const base='http://127.0.0.1:'+port;
let context,gateway;
// Chromium can abort the first navigation to a just-loaded extension page
// (`net::ERR_ABORTED; maybe frame was detached?`, #1964). Retry only that.
async function openExtensionPage(page,url){
 for(let attempt=1;;attempt++){
  try {return await page.goto(url);}
  catch(error){
   if(attempt>=3||!String(error?.message).includes('ERR_ABORTED'))throw error;
   await new Promise(r=>setTimeout(r,250*attempt));
  }
 }
}
try {
 await writeFile(join(temp,'config.json'),JSON.stringify({providers:[]}));
 await cp(root,join(temp,'extension'),{recursive:true});
 const manifest=JSON.parse(await readFile(join(temp,'extension/manifest.json'),'utf8'));
 // Host permission consent is pregranted for this isolated fixture. Production JS is unchanged.
 manifest.host_permissions=['http://127.0.0.1/*'];
 await writeFile(join(temp,'extension/manifest.json'),JSON.stringify(manifest));
 gateway=spawn(binary,['--config',join(temp,'config.json')],{cwd:temp,stdio:'ignore',env:{
  PATH:process.env.PATH,HOME:temp,PORT:String(port),TOKIO_WORKER_THREADS:'2',
  CHAT_GATEWAY_SESSION_STORE:'vault',CHAT_GATEWAY_VAULT_KEY:randomBytes(32).toString('hex'),
  CHAT_GATEWAY_MEMORY_PATH:join(temp,'memory.sqlite3'),CHAT_GATEWAY_EMBEDDED_BROWSER:'disabled',
  ...(process.env.LD_LIBRARY_PATH?{LD_LIBRARY_PATH:process.env.LD_LIBRARY_PATH}:{}),
 }});
 let ready=false;
 for(let i=0;i<200;i++){
  if(gateway.exitCode!==null) throw new Error('Gateway exited during extension acceptance');
  try {ready=(await fetch(base+'/health')).ok;}catch{}
  if(ready)break;await new Promise(r=>setTimeout(r,100));
 }
 assert.ok(ready,'gateway health');
 context=await chromium.launchPersistentContext(join(temp,'profile'),{
  channel:"chromium",headless:true,chromiumSandbox:true,
  ...(process.env.CHAT_GATEWAY_CHROMIUM_PATH?{executablePath:process.env.CHAT_GATEWAY_CHROMIUM_PATH}:{}),
  ignoreDefaultArgs:['--disable-extensions'],args:['--disable-extensions-except='+join(temp,'extension'),'--load-extension='+join(temp,'extension')],
 });
 context.on('response',async response=>{if(response.url()===base+'/relay/v1/status'){const headers=await response.request().allHeaders();console.log('Provider status HTTP:',response.status(),'Origin:',headers.origin||'(absent)');}});
 const worker=context.serviceWorkers()[0]||await context.waitForEvent('serviceworker');
 const id=new URL(worker.url()).host;
 const popup=await context.newPage();await openExtensionPage(popup,'chrome-extension://'+id+'/popup.html');
 assert.equal(await popup.locator('#code').isVisible(),false);
 await popup.locator('#gateway').fill(base);
 const approvalTab=context.waitForEvent('page');
 await popup.locator('#pair').click();
 const approval=await approvalTab;await approval.waitForLoadState('domcontentloaded');
 await popup.close();
 const [response]=await Promise.all([approval.waitForNavigation(),approval.getByRole('button',{name:'Approve connection'}).click()]);
 assert.equal(response.status(),200,'native Chromium form submission must retain a valid Origin');
 await approval.getByText('Connection approved.',{exact:false}).waitFor();
 const reopened=await context.newPage();
 // Simulate a stale worker that does not handle the popup's polling message.
 // The real approval request, owner confirmation and later exchange stay real.
 await reopened.addInitScript(() => {
  const sendMessage=chrome.runtime.sendMessage.bind(chrome.runtime);
  globalThis.restoreConnectionWorker=()=>{chrome.runtime.sendMessage=sendMessage;};
  chrome.runtime.sendMessage=async message=>message?.type==='poll-connection'?undefined:sendMessage(message);
 });
 await openExtensionPage(reopened,'chrome-extension://'+id+'/popup.html');
 await reopened.locator('#message').filter({hasText:'connection worker did not respond'}).waitFor();
 assert.equal(await reopened.locator('#pairing').isVisible(),true);
 console.log('PASS missing worker acknowledgement is actionable instead of showing endless approval waiting');
 await reopened.evaluate(()=>{restoreConnectionWorker();return updateConnection();});
 await reopened.locator('#linked:not([hidden])').waitFor({timeout:20000});
 try {await reopened.locator('#status li').first().waitFor();} catch(error) {console.log('Provider dashboard message:',await reopened.locator('#message').innerText());throw error;}
 assert.equal(await reopened.locator('#status li').count(),10);
 console.log('PASS real Chromium extension URL-only approval, popup closure and provider dashboard');
 // An upgraded legacy installation may retain a token but have no learned ID.
 // Fail closed and offer owner approval instead of trapping the popup on 403.
 await rm(join(temp,'sessions/relay-extension-id'));
 // Revocation is now checked by the connected-only 30s popup heartbeat.
 // Allow one complete bounded period plus scheduling jitter, instead of
 // assuming the removed unconditional 10s interval still exists.
 await reopened.locator('#pairing:not([hidden])').waitFor({timeout:40000});
 assert.equal(await reopened.locator('#linked').isVisible(),false);
 const stored=await worker.evaluate(()=>chrome.storage.local.get(['token']));
 assert.equal(Boolean(stored.token),false);
 console.log('PASS missing or revoked identity prompts fresh local approval without exposing a token');
} finally {
 await context?.close();
 if(gateway&&gateway.exitCode===null){
  const stopped=new Promise(r=>gateway.once('exit',r));gateway.kill('SIGTERM');
  const timer=setTimeout(()=>gateway.kill('SIGKILL'),30000);await stopped;clearTimeout(timer);
 }
 await rm(temp,{recursive:true,force:true});
}
