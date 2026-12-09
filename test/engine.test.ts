import { waitFor } from './helpers.js';
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { mkdtempSync, rmSync, mkdirSync, realpathSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { Engine, SendError, type Sender } from '../src/engine.js';
import { RuntimeError, type Runtime } from '../src/runtime.js';
import { Store, type Incoming } from '../src/store.js';
import { Tasks } from '../src/tasks.js';
import { conversationControl } from '../src/conversation-control.js';
import { awaitMcpApproval } from '../src/mcp-write-approval.js';
import type { Config } from '../src/config.js';
import { holdCliMaintenance } from '../src/cli-maintenance.js';

test('shared writable directories serialize distinct chats while all tasks run in private scratch directories',async t=>{
  const dir=realpathSync(mkdtempSync(join(tmpdir(),'namo-directory-engine-'))),store=new Store(join(dir,'bot.sqlite'));
  const source=join(dir,'source');mkdirSync(source);
  let active=0,max=0;const runs:string[]=[];
  const engine=new Engine(store,{async run(r){runs.push(r.cwd);active++;max=Math.max(max,active);await new Promise(resolve=>setTimeout(resolve,40));active--;return{text:'done',threadId:r.cwd,turnId:'turn'};}},
    {async send(_c,_text,id){return id;}},{dataDir:dir,concurrency:4,feishu:{appId:'app',appSecret:'test',domain:'feishu',requireMention:true,allowedUserIds:['user','bob'],allowedChatIds:[]},
    codex:{bin:'codex',home:join(dir,'auth'),timeoutMs:1000,sandbox:'workspace-write',directories:[source],allowLocalCommits:true}});
  t.after(async()=>{await engine.stop();store.close();rmSync(dir,{recursive:true,force:true});});
  engine.start();engine.accept(msg('first'));engine.accept({...msg('second','other'),senderId:'bob'});
  await wait(()=>store.get('first')?.state==='replied'&&store.get('second')?.state==='replied');
  assert.equal(runs.length,2);assert.equal(max,1);assert.notEqual(runs[0],runs[1]);assert.ok(runs.every(path=>path.startsWith(join(dir,'workspaces'))));
  const tasks=new Tasks(store);for(const key of ['first','second'])assert.ok(tasks.directories(tasks.get(store.get(key)!.taskId!)!).includes(source));
});

const msg = (key: string, chatKey = 'chat', text = 'hello'): Incoming => ({ key, chatKey, chatId: chatKey, messageId: key, senderId: 'user', text });
const wait = (condition: () => boolean, timeoutMs = 4000) => waitFor(condition, timeoutMs);

test('CLI maintenance survives receiver startup, leaves new tasks queued and resumes after release', async t => {
  const dir = mkdtempSync(join(tmpdir(), 'namo-cli-maintenance-')), store = new Store(join(dir, 'bot.sqlite'));
  let runs = 0;
  const engine = new Engine(store, { async run() { runs++; return { text: 'done', threadId: 'thread', turnId: 'turn' }; } },
    { async send(_chat, _text, id) { return id; } }, { dataDir: dir, concurrency: 2 });
  t.after(async () => { await engine.stop(); store.close(); rmSync(dir, { recursive: true, force: true }); });
  const maintenance = holdCliMaintenance({ dataDir: dir });
  assert.ok(maintenance);
  maintenance.child(process.pid);
  engine.start();
  assert.equal(engine.accept(msg('during-update')), true);
  await engine.pump();
  assert.equal(store.get('during-update')?.state, 'queued');
  assert.equal(runs, 0);
  assert.equal(holdCliMaintenance({ dataDir: dir }), undefined);
  maintenance.release();
  await wait(() => store.get('during-update')?.state === 'replied');
  assert.equal(runs, 1);

  store.db.prepare("INSERT INTO settings VALUES('maintenance','cli-update:2147483647:0:dead')").run();
  assert.equal(engine.accept(msg('after-updater-exit')), true);
  await wait(() => store.get('after-updater-exit')?.state === 'replied');
  assert.equal(runs, 2);
});

test('recovered control commands never run as model prompts', async t => {
  const dir = mkdtempSync(join(tmpdir(), 'bot-engine-')); const store = new Store(join(dir, 'bot.sqlite'));
  store.enqueue(msg('status', 'chat', '/status'));
  let calls = 0;
  const engine = new Engine(store, { async run() { calls++; throw new Error('must not run'); } },
    { async send(_chat, _text, uuid) { return uuid; } }, { dataDir: dir, concurrency: 2 });
  t.after(async () => { await engine.stop(); store.close(); rmSync(dir, { recursive: true, force: true }); });
  engine.start(); await wait(() => store.get('status')?.state === 'replied'); assert.equal(calls, 0);
});

test('a completed result pending delivery is sent after restart without another model call', async t => {
  const dir = mkdtempSync(join(tmpdir(), 'bot-engine-')); const file = join(dir, 'bot.sqlite');
  const before = new Store(file); before.enqueue(msg('a')); before.claim('a'); before.finish('a', 'saved answer'); before.close();
  const store = new Store(file); let calls = 0; const sent: string[] = [];
  const engine = new Engine(store, { async run() { calls++; throw new Error('must not run'); } },
    { async send(_chat, text, uuid) { sent.push(text); return uuid; } }, { dataDir: dir, concurrency: 2 });
  t.after(async () => { await engine.stop(); store.close(); rmSync(dir, { recursive: true, force: true }); });
  engine.start(); await wait(() => store.get('a')?.state === 'replied'); assert.equal(calls, 0); assert.deepEqual(sent, ['saved answer']);
});

test('end-to-end queues serialize a chat, run other chats, and deduplicate deliveries', async t => {
  const dir = mkdtempSync(join(tmpdir(), 'bot-engine-'));
  const store = new Store(join(dir, 'bot.sqlite'));
  const started: string[] = []; let live = 0; let max = 0;
  const runtime: Runtime = { async run(r) {
    started.push(r.prompt); live++; max = Math.max(max, live);
    const threadId = r.threadId ?? r.cwd; r.onThread(threadId); r.onTurn('turn');
    await new Promise(resolve => setTimeout(resolve, 40)); live--;
    return { text: 'answer', threadId, turnId: 'turn' };
  } };
  const sent: string[] = [];
  const sender: Sender = { async send(_chat, content, uuid) { if (content === 'answer') sent.push(uuid); return uuid; } };
  const engine = new Engine(store, runtime, sender, { dataDir: dir, concurrency: 2 });
  t.after(async () => { await engine.stop(); store.close(); rmSync(dir, { recursive: true, force: true }); });
  engine.accept(msg('a')); engine.accept(msg('b')); engine.accept(msg('c', 'other'));
  assert.equal(started.length, 0); engine.start();
  assert.equal(engine.accept(msg('a')), false);
  await wait(() => store.get('b')?.state === 'replied');
  assert.equal(started.length, 3); assert.equal(max, 2); assert.equal(sent.length, 3);
  assert.match(started[0], /"message_id":"a"/); assert.match(started[1], /"message_id":"c"/); assert.match(started[2], /"message_id":"b"/);
});

test('cancel immediately interrupts a running request and cancels queued work', async t => {
  const dir = mkdtempSync(join(tmpdir(), 'bot-engine-')); const store = new Store(join(dir, 'bot.sqlite'));
  let started = 0;
  const runtime: Runtime = { run(r) { started++; return new Promise((_resolve, reject) => r.signal.addEventListener('abort', () => reject(new RuntimeError('cancelled')), { once: true })); } };
  const engine = new Engine(store, runtime, { async send(_chat, _text, uuid) { return uuid; } }, { dataDir: dir, concurrency: 2 });
  t.after(async () => { await engine.stop(); store.close(); rmSync(dir, { recursive: true, force: true }); });
  engine.start(); engine.accept(msg('a')); engine.accept(msg('b')); await wait(() => started === 1);
  engine.accept(msg('cancel', 'chat', '/cancel')); await wait(() => store.get('a')?.state === 'failed' && store.get('b')?.state === 'failed');
  assert.equal(started, 1); assert.equal(store.get('cancel')?.state, 'replied');
});

test('ambiguous transport failure never re-executes the model or blindly resends', async t => {
  const dir = mkdtempSync(join(tmpdir(), 'bot-engine-')); const store = new Store(join(dir, 'bot.sqlite'));
  let calls = 0; let deliveries = 0;
  const runtime: Runtime = { async run() { calls++; return { text: 'answer', threadId: 't', turnId: 'r' }; } };
  const sender: Sender = { async send(_c, text, uuid) { if (text === 'answer') { deliveries++; throw new SendError(true, 'timeout'); } return uuid; } };
  const engine = new Engine(store, runtime, sender, { dataDir: dir, concurrency: 2 });
  t.after(async () => { await engine.stop(); store.close(); rmSync(dir, { recursive: true, force: true }); });
  engine.start(); engine.accept(msg('a')); await wait(() => store.get('a')?.state === 'delivery_unknown');
  for (let i = 0; i < 10; i++) await engine.pump();
  assert.equal(calls, 1); assert.equal(deliveries, 1);
});

test('receipt storage failure stops dispatch and leaves sending evidence for reconciliation', async t => {
  const dir = mkdtempSync(join(tmpdir(), 'bot-engine-')); const store = new Store(join(dir, 'bot.sqlite'));
  store.enqueue(msg('a')); store.claim('a'); store.finish('a', 'answer');
  store.db.exec("CREATE TRIGGER fail_receipt BEFORE UPDATE OF state ON outbox WHEN NEW.state='sent' BEGIN SELECT RAISE(ABORT, 'disk_error'); END");
  let deliveries = 0; let fatal = '';
  const engine = new Engine(store, { async run() { throw new Error('must not run'); } },
    { async send() { deliveries++; return 'platform-message'; } }, { dataDir: dir, concurrency: 2 }, s => s, () => {}, code => { fatal = code; });
  t.after(async () => { await engine.stop(); store.close(); rmSync(dir, { recursive: true, force: true }); });
  engine.start(); await wait(() => fatal !== ''); assert.equal(fatal, 'outbox_storage_error');
  for (let i = 0; i < 5; i++) await engine.pump(); assert.equal(deliveries, 1);
  store.db.exec('DROP TRIGGER fail_receipt'); assert.equal(store.recover().unknown, 1);
});

test('directory listing is a control command and tasks always use isolated scratch',async t=>{
 const dir=mkdtempSync(join(tmpdir(),'namo-directory-engine-')),store=new Store(join(dir,'bot.sqlite'));
 const runs:string[]=[],engine=new Engine(store,{async run(r){runs.push(r.cwd);return {text:'answer',threadId:'t',turnId:'r'};}},{async send(_c,_t,id){return id;}},
 {dataDir:dir,concurrency:1,codex:{bin:'codex',home:join(dir,'auth'),sandbox:'workspace-write',timeoutMs:1000,directories:[dir]}});
 t.after(async()=>{await engine.stop();store.close();rmSync(dir,{recursive:true,force:true});});
 engine.accept(msg('list','chat','/directories'));assert.equal(store.get('list')?.taskId,null);
 assert.match(String(store.db.prepare("SELECT content FROM outbox WHERE inboxKey='list'").get()?.content),/可访问目录/);
 engine.accept(msg('a'));engine.start();await wait(()=>store.get('a')?.state==='replied');assert.notEqual(runs[0],dir);
});


test('natural control operations use real ownership, durable delivery and scoped sessions',t=>{
 const dir=mkdtempSync(join(tmpdir(),'namo-control-')),store=new Store(join(dir,'db'));t.after(()=>{store.close();rmSync(dir,{recursive:true,force:true});});
 const envelope={version:1 as const,type:'text' as const,kind:'instruction' as const,chatType:'p2p' as const,scopeKey:'chat',materials:[],limitations:[]};
 const m:Incoming={key:'app:current',messageId:'current',chatKey:'chat',chatId:'chat',senderId:'user',text:'查看任务并发送文件',envelope};
 const old:Incoming={...m,key:'app:old',messageId:'old',text:'old work'};store.enqueue(old);const tasks=new Tasks(store),workspace={cwd:dir,policyHash:'p'};
 const prior=tasks.create(store.get(old.key)!,workspace);store.db.prepare("UPDATE tasks SET state='succeeded' WHERE id=?").run(prior.id);
 store.enqueue(m);const current=tasks.create(store.get(m.key)!,workspace,undefined,undefined,'task-model');store.db.prepare("UPDATE tasks SET state='running' WHERE id=?").run(current.id);
 const config={dataDir:dir,codex:{bin:'codex',home:join(dir,'home'),timeoutMs:1000,model:'agent-default',directories:[],denyPaths:[]},feishu:{domain:'feishu',appId:'app',allowedUserIds:['user'],allowedChatIds:[]}} as unknown as Config;
 const run=(args:unknown,call='call')=>conversationControl(store,config,m,current,args,call,x=>x,()=>true) as {result:any;error?:string};
 assert.deepEqual(run({operation:'tasks'}).result.map((x:{id:string})=>x.id),[prior.id]);
 assert.match(run({operation:'task',id:prior.id}).result,/任务/);
 const change=run({operation:'set_model',value:'new-agent-model'},'change-model').result;
 assert.ok(change.includes('**本次任务模型**  `task-model`'));
 const readModel=run({operation:'model'}).result;
 assert.ok(readModel.startsWith('**本次任务模型**  `task-model`'));
 assert.ok(readModel.includes('**新任务模型**  `new-agent-model`'));
 const quoted={...m,envelope:{...envelope,parentId:'prior-message'}};
 const quotedModel=conversationControl(store,config,quoted,current,{operation:'model'},'quote-model',x=>x,()=>true);
 assert.match((quotedModel as {result:string}).result,/^\*\*本次任务模型\*\*  `task-model`/);
 const queryPendingModel=(id?:string)=>conversationControl(store,config,m,current,{operation:'model',id},'pending-model',x=>x,()=>true,{outOfBand:true}) as {result:string};
 assert.ok(queryPendingModel(current.id).result.startsWith(`**任务 ${current.id} 的模型**  \`task-model\``));
 assert.doesNotMatch(queryPendingModel().result,/`task-model`/);
 assert.match(queryPendingModel().result,/new-agent-model/);
 assert.match(run({operation:'deliver',path:'result.pdf'},'delivery').result,/已登记/);
 assert.equal(store.db.prepare('SELECT path FROM artifact_intents WHERE taskId=?').get(current.id)?.path,'result.pdf');
 assert.match(run({operation:'deliver',path:'other.pdf'},'delivery-2').result,/已有/);
 assert.match(run({operation:'stage_material',value:'参考资料'},'material').result,/已暂存/);
 assert.equal(store.db.prepare("SELECT text FROM inbox WHERE state='material'").get()?.text,'参考资料');
 assert.match(run({operation:'stage_material',value:'参考资料'},'material').result,/已经处理/);
 assert.equal(run({operation:'set_profile',field:'name',value:'Seven'},'profile').result.name,'Seven');
 assert.match(run({operation:'set_profile',field:'name',value:'Seven'},'profile').result,/已经处理/);
 store.saveThread(tasks.sessionKey(current),'old-thread');
 assert.match(run({operation:'refresh_session'},'refresh').result,/已准备刷新/);
 tasks.finishRefresh(current);assert.ok(store.db.prepare('SELECT 1 FROM settings WHERE key=?').get(tasks.refreshKey(current)));
 assert.equal(run({operation:'new_session'},'session').result,'已准备新会话，下一条任务将使用新上下文。');
 assert.equal(tasks.binding(m),undefined);
 const attacker={...m,senderId:'other'};
 assert.ok((conversationControl(store,config,attacker,current,{operation:'task',id:prior.id},'x',x=>x,()=>true) as {error:string}).error);
});


for (const stopMessage of ['停止','请停止当前任务']) test(`"${stopMessage}" interrupts a running task without waiting in its queue`,async t=>{
 const dir=mkdtempSync(join(tmpdir(),'namo-stop-natural-')),store=new Store(join(dir,'db'));let started=0;
 const engine=new Engine(store,{run(r){started++;return new Promise((_resolve,reject)=>r.signal.addEventListener('abort',()=>reject(new RuntimeError('cancelled')),{once:true}));}},
  {async send(_c,_text,id){return id;}},{dataDir:dir,concurrency:1});
 t.after(async()=>{await engine.stop();store.close();rmSync(dir,{recursive:true,force:true});});
 engine.start();engine.accept(msg('work'));await wait(()=>started===1);
 engine.accept(msg('stop','chat',stopMessage));await wait(()=>new Tasks(store).get(store.get('work')!.taskId!)?.state==='cancelled');
 assert.equal(started,1);assert.equal(store.get('stop')?.text,stopMessage);
 assert.equal(new Tasks(store).get(store.get('work')!.taskId!)?.state,'cancelled');
});

test('a quoted Claude update becomes a follow-up and a mixed pause interrupts before that follow-up',async t=>{
 const dir=mkdtempSync(join(tmpdir(),'namo-claude-follow-up-')),store=new Store(join(dir,'db'));let started=0;
 const engine=new Engine(store,{run(r){started++;return new Promise((_resolve,reject)=>r.signal.addEventListener('abort',()=>reject(new RuntimeError('cancelled')),{once:true}));}},
  {async send(_c,_text,id){return id;}},{dataDir:dir,concurrency:1});
 t.after(async()=>{await engine.stop();store.close();rmSync(dir,{recursive:true,force:true});});
 engine.start();engine.accept({...msg('work'),envelope:{version:1,type:'text',kind:'instruction',chatType:'p2p',scopeKey:'chat',materials:[],limitations:[]}});await wait(()=>started===1);
 const tasks=new Tasks(store),running=tasks.get(store.get('work')!.taskId!)!;
 const selection=JSON.stringify({profileId:'claude',adapter:'claude',revision:'test'});
 store.db.prepare('INSERT INTO execution_bindings(subjectId,selection) VALUES(?,?)').run(running.id,selection);
 store.db.prepare('INSERT INTO execution_bindings(subjectId,selection) VALUES(?,?)').run(running.workstreamId,selection);
 const quoted=(key:string,text:string):Incoming=>({...msg(key,'chat',text),envelope:{version:1,type:'text',kind:'instruction',chatType:'p2p',scopeKey:'chat',parentId:'work',materials:[],limitations:[]}});
 engine.accept(quoted('update','核对提交作者后再发布'));
 const next=tasks.get(store.get('update')!.taskId!)!;
 assert.equal(next.state,'queued');assert.equal(next.workstreamId,running.workstreamId);
 assert.equal(tasks.selection(next.id)?.adapter,'claude');
 assert.equal(tasks.revisions(running.id).length,0);
 engine.accept(quoted('pause','先暂停推送，核对远端状态再继续'));
 await wait(()=>tasks.get(running.id)?.state==='cancelled');
 assert.equal(store.get('work')?.cancelRequested,1);
 assert.ok(store.get('pause')?.taskId);
 assert.equal(tasks.get(store.get('pause')!.taskId!)?.workstreamId,running.workstreamId);
});

test('explicit personal commands work in a private reply without changing their identity checks',t=>{
 const dir=mkdtempSync(join(tmpdir(),'namo-quoted-commands-')),store=new Store(join(dir,'db'));
 t.after(()=>{store.close();rmSync(dir,{recursive:true,force:true});});
 const engine=new Engine(store,{async run(){throw Error('unexpected model task');}},
  {async send(_c,_text,id){return id;}},{dataDir:dir,concurrency:1,
  codex:{bin:'codex',home:join(dir,'auth'),sandbox:'workspace-write',timeoutMs:1000,directories:[]},
  feishu:{appId:'app',appSecret:'fixture',domain:'feishu',allowedUserIds:['user'],allowedChatIds:[],requireMention:true}});
 const quoted=(key:string,text:string):Incoming=>({...msg(key,'chat',text),envelope:{version:1,type:'text',kind:'instruction',chatType:'p2p',scopeKey:'chat',parentId:'earlier-card',materials:[],limitations:[]}});
 for(const [key,command] of [['agent','/agent'],['model','/model'],['profile','/profile']] as const){
   engine.accept(quoted(key,command));
   const result=String(store.db.prepare("SELECT content FROM outbox WHERE inboxKey=? AND kind='result'").get(key)?.content);
   assert.doesNotMatch(result,/单独发送|不带附件/);
   assert.notEqual(result,'undefined');
 }
});


test('natural approval reaches a waiting operation without accepting another user',async t=>{
 const dir=mkdtempSync(join(tmpdir(),'namo-natural-approval-')),store=new Store(join(dir,'db'));
 const engine=new Engine(store,{async run(){throw Error('unexpected');}},{async send(_c,_t,id){return id;}},{dataDir:dir,concurrency:1});
 t.after(async()=>{await engine.stop();store.close();rmSync(dir,{recursive:true,force:true});});
 store.enqueue(msg('source'));const tasks=new Tasks(store),task=tasks.create(store.get('source')!,{cwd:dir,policyHash:'p'});store.db.prepare("UPDATE tasks SET state='running' WHERE id=?").run(task.id);
 const pending=awaitMcpApproval(store,task,'remote','https://example.com/mcp','write',{},'scope',new AbortController().signal,()=>true);
 const key=String(store.db.prepare("SELECT key FROM settings WHERE key LIKE 'mcp-approval:%'").get()?.key),id=key.slice('mcp-approval:'.length);
 engine.accept({...msg('other','chat',`确认操作 ${id}`),senderId:'other'});
 assert.equal(JSON.parse(String(store.db.prepare('SELECT value FROM settings WHERE key=?').get(key)?.value)).state,'pending');
 engine.accept({...msg('approved','chat',`确认操作 ${id}`),envelope:{version:1,type:'text',kind:'instruction',chatType:'p2p',scopeKey:'chat',parentId:'approval-card',materials:[],limitations:[]}});const finalize=await pending;finalize('completed');
 assert.equal(JSON.parse(String(store.db.prepare('SELECT value FROM settings WHERE key=?').get(key)?.value)).state,'completed');
});

test('an unusable chat workspace is answered instead of crashing the receiver',async t=>{
 const dir=mkdtempSync(join(tmpdir(),'namo-workspace-unavailable-')),store=new Store(join(dir,'db'));let runs=0;const sent:string[]=[];
 writeFileSync(join(dir,'workspaces'),'not a directory');
 const engine=new Engine(store,{async run(){runs++;return{text:'done',threadId:'t',turnId:'turn'};}},
  {async send(_c,text,id){sent.push(text);return id;}},{dataDir:dir,concurrency:1});
 t.after(async()=>{await engine.stop();store.close();rmSync(dir,{recursive:true,force:true});});
 engine.start();assert.equal(engine.accept(msg('a')),true);
 await wait(()=>sent.some(text=>text.includes('workspace_unavailable')));
 assert.equal(runs,0);assert.equal(store.get('a')?.taskId,null);
});

test('an outbox row that cannot be prepared fails definitively and later replies still send',async t=>{
 const dir=mkdtempSync(join(tmpdir(),'namo-outbox-prepare-')),store=new Store(join(dir,'db'));const sent:string[]=[];
 const engine=new Engine(store,{async run(){return{text:'done',threadId:'t',turnId:'turn'};}},
  {async send(_c,text,id){sent.push(text);return id;}},{dataDir:dir,concurrency:1});
 t.after(async()=>{await engine.stop();store.close();rmSync(dir,{recursive:true,force:true});});
 store.enqueue(msg('broken'));store.addOutput('broken','notice','never sent');
 store.db.prepare("UPDATE outbox SET route='{' WHERE inboxKey='broken'").run();
 engine.start();await wait(()=>store.db.prepare("SELECT state FROM outbox WHERE inboxKey='broken'").get()?.state==='failed');
 assert.equal(store.db.prepare("SELECT error FROM outbox WHERE inboxKey='broken'").get()?.error,'delivery_prepare_failed');
 engine.accept(msg('next','other'));await wait(()=>store.get('next')?.state==='replied');
 assert.deepEqual(sent.filter(text=>text==='never sent'),[]);
});
