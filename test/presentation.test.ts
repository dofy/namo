import { waitFor } from './helpers.js';
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { Store, type Incoming, type Outbox } from '../src/store.js';
import { Engine, SendError, type Sender } from '../src/engine.js';
import { Tasks, PROGRESS_DELAY_MS } from '../src/tasks.js';
import { RuntimeError, type Runtime, type RunRequest, type RunResult } from '../src/runtime.js';
import { evidenceBrief, taskStatus } from '../src/presentation.js';
import { readEvidence } from '../src/evidence.js';
import { parseConfig } from '../src/config.js';
import { Waits } from '../src/waits.js';
import { Cards, renderTaskCard } from '../src/cards.js';
import { Feedback } from '../src/feedback.js';
import { cardMarkdown, resultMarkdown, hasMarkdown, openFence, plainMessage, richPost, splitDisplay } from '../src/richtext.js';
import { enqueueTitle, savedTitle, titleJobKey } from '../src/title-summary.js';

const answer = { text: 'pong，在。', threadId: 'thread', turnId: 'turn' };
const message = (key: string, text = 'ping', senderId = 'alice'): Incoming => ({ key, messageId: key, chatKey: 'chat', chatId: 'chat', senderId, text });

function fixture(t: { after(f: () => Promise<void>): void }, runtime: Runtime = { async run() { return answer; } }, failProgress = false) {
  const dir = mkdtempSync(join(tmpdir(), 'namo-presentation-')), store = new Store(join(dir, 'bot.sqlite'));
  const texts: string[] = [], cards: any[] = [], tasks = new Tasks(store);
  const engine = new Engine(store, runtime, {
    async send(_c, text, uuid) { texts.push(text); return uuid; },
    async sendCard(_c, card, uuid) { cards.push(card); if (failProgress && cards.length === 1) throw new SendError(true, 'timeout'); return uuid; },
  }, { dataDir: dir, concurrency: 1, feishu: { cards: true } });
  t.after(async () => { await engine.stop(); store.close(); rmSync(dir, { recursive: true, force: true }); });
  const age = (key: string) => store.db.prepare("UPDATE outbox SET createdAt=? WHERE inboxKey=? AND kind='progress'").run(Date.now() - PROGRESS_DELAY_MS - 1, key);
  return { store, tasks, engine, texts, cards, age };
}
function held() {
  let request: RunRequest | undefined, resolve: ((r: RunResult) => void) | undefined;
  const runtime: Runtime = { run(r) { request = r; return new Promise((yes, no) => { resolve = yes; r.signal.addEventListener('abort', () => no(new RuntimeError('cancelled')), { once: true }); }); } };
  return { runtime, started: () => !!request, finish: () => resolve!(answer) };
}

test('quick conversation sends one plain answer while retaining task and run records', async t => {
  const f = fixture(t); f.engine.start(); f.engine.accept(message('ping'));
  await waitFor(() => f.store.get('ping')?.state === 'replied');
  assert.deepEqual(f.texts, ['pong，在。']); assert.equal(f.cards.length, 0);
  assert.equal(f.store.db.prepare('SELECT COUNT(*) n FROM tasks').get()?.n, 1);
  assert.equal(f.store.db.prepare('SELECT COUNT(*) n FROM task_runs').get()?.n, 1);
  assert.equal(f.store.db.prepare("SELECT state FROM outbox WHERE kind='progress'").get()?.state, 'suppressed');
  assert.equal(JSON.parse(String(f.store.db.prepare("SELECT payload FROM outbox WHERE kind='result'").get()?.payload)).noCard, true);
  assert.equal(f.engine.accept(message('ping')), false);
});

test('long task gets a compact progress card and a separate visible answer', async t => {
  const hold = held(), f = fixture(t, hold.runtime); f.engine.start(); f.engine.accept(message('slow'));
  await waitFor(hold.started); assert.equal(f.cards.length, 0);
  f.age('slow'); await f.engine.pump(); await waitFor(() => f.cards.length === 1);
  const visible = JSON.stringify(f.cards[0]);
  assert.match(visible, /进行中/); assert.match(visible, /查看执行记录/); assert.doesNotMatch(visible, /停止任务/);
  assert.doesNotMatch(visible, /N-[A-F0-9]{12}|W-[A-F0-9]{12}|输入版本|接收记录|\/amend/);
  hold.finish(); await waitFor(() => f.store.get('slow')?.state === 'replied');
  await f.engine.pump(); assert.equal(f.cards.length, 2); assert.deepEqual(f.texts, []);
  assert.ok(JSON.stringify(f.cards[1]).includes(answer.text));
});

test('queued task reports waiting, and never-sent progress is suppressed on cancellation', async t => {
  const hold = held(), f = fixture(t, hold.runtime); f.engine.start(); f.engine.accept(message('active'));
  await waitFor(hold.started); f.engine.accept(message('queued')); f.age('queued');
  await f.engine.pump(); await waitFor(() => f.cards.some(card=>/排队中|正在排队/.test(JSON.stringify(card))));
  f.engine.accept(message('queued-two')); f.age('queued-two'); f.tasks.progress();
  const task = f.tasks.get(f.store.get('queued-two')!.taskId!)!;
  assert.equal(f.tasks.cancel(task), true);
  assert.equal(f.store.db.prepare("SELECT state FROM outbox WHERE inboxKey='queued-two' AND kind='progress'").get()?.state, 'suppressed');
  hold.finish();
  // The second task also enters the controllable runtime; cancel it during cleanup.
  await waitFor(() => f.store.get('active')?.state === 'replied');
});

test('completion suppresses a ready but unsent progress prompt before final delivery', async t => {
  const hold = held(), f = fixture(t, hold.runtime); f.engine.start(); f.engine.accept(message('race'));
  await waitFor(hold.started); f.age('race'); f.tasks.progress();
  assert.equal(f.store.db.prepare("SELECT state FROM outbox WHERE kind='progress'").get()?.state, 'pending');
  hold.finish(); await waitFor(() => f.store.get('race')?.state === 'replied');
  assert.equal(f.cards.length, 0); assert.deepEqual(f.texts, [answer.text]);
  assert.equal(f.store.db.prepare("SELECT state FROM outbox WHERE kind='progress'").get()?.state, 'suppressed');
});

test('unknown progress send remains unknown after completion and is not retried', async t => {
  const hold = held(), f = fixture(t, hold.runtime, true); f.engine.start(); f.engine.accept(message('unknown'));
  await waitFor(hold.started); f.age('unknown'); await f.engine.pump();
  await waitFor(() => f.store.db.prepare("SELECT state FROM outbox WHERE kind='progress'").get()?.state === 'unknown');
  hold.finish(); await waitFor(() => f.store.get('unknown')?.state === 'replied');
  assert.equal(f.cards.length, 1); assert.equal(f.texts.length, 1);
  assert.equal(f.store.db.prepare("SELECT state FROM outbox WHERE kind='progress'").get()?.state, 'unknown');
});

test('result card keeps the answer and actionable failures; details keep evidence without raw JSON', async t => {
  let runs = 0;
  const f = fixture(t, { async run(r) {
    runs++; r.onEvidence?.({ id: 'one', kind: 'command', label: 'pnpm test', status: 'completed', exitCode: 0 });
    r.onEvidence?.({ id: 'two', kind: 'command', label: 'node（参数未保存）', status: 'failed', exitCode: 7 });
    return { ...answer, text: '文件已处理。' };
  } });
  f.engine.start(); f.engine.accept(message('work')); await waitFor(() => f.store.get('work')?.state === 'replied');
  assert.equal(f.cards.length, 1); const card = JSON.stringify(f.cards[0]);
  assert.match(card, /文件已处理。/); assert.match(card, /1 项操作失败/);
  assert.doesNotMatch(card, /工作线|输入版本|退出码|N-[A-F0-9]{12}|检查通过/);
  const token = f.store.db.prepare("SELECT a.token,o.platformId FROM card_actions a JOIN outbox o ON o.id=a.outboxId WHERE a.action='details'").get()!;
  const event = { operator: { open_id: 'alice' }, context: { open_chat_id: 'chat', open_message_id: String(token.platformId) }, action: { value: { namo: String(token.token) } } };
  assert.equal(f.engine.acceptCard({ ...event, operator: { open_id: 'bob' } }).toast.type, 'error');
  assert.equal(f.engine.acceptCard(event).toast.type, 'info');
  await waitFor(() => f.texts.length > 0);
  assert.match(f.texts.join(''), /退出码 7/); assert.match(f.texts.join(''), /平台已接受，未确认是否已读/);
  assert.doesNotMatch(f.texts.join(''), /"runId"|"inputVersion"|"runners"|"owner"/);
  f.engine.acceptCard(event); assert.equal(runs, 1);
  const task = f.tasks.get(f.store.get('work')!.taskId!)!;
  assert.equal(readEvidence(f.store, task.id)[0].items[1].exitCode, 7);
});

test('status and latest-task commands are readable and preserve ownership', async t => {
  const f = fixture(t); f.engine.start(); f.engine.accept(message('owned')); await waitFor(() => f.store.get('owned')?.state === 'replied');
  const id = f.store.get('owned')!.taskId!;
  f.engine.accept(message('status', '/status')); f.engine.accept(message('latest', '/task'));
  f.engine.accept(message('denied', `/task ${id}`, 'bob'));
  await waitFor(() => f.store.get('denied')?.state === 'replied');
  assert.match(f.texts.join('\n'), /服务可用/); assert.match(f.texts.join('\n'), /未找到可访问/);
  const latest = f.store.db.prepare("SELECT content FROM outbox WHERE inboxKey='latest'").get()!;
  assert.match(String(latest.content), /已完成/); assert.doesNotMatch(String(latest.content), /workstream|inputVersion|"execution"/);
});

test('detail distinguishes mixed delivery states and empty evidence never invents validation', t => {
  const f = fixture(t); f.engine.accept(message('task')); const task = f.tasks.get(f.store.get('task')!.taskId!)!;
  f.tasks.start(task); f.store.addOutput(task.inboxKey, 'result', 'x'.repeat(2100));
  f.store.db.prepare("UPDATE outbox SET state='sent' WHERE kind='result' AND part=0").run();
  assert.match(taskStatus(f.store, task), /等待发送/);
  f.store.db.prepare("UPDATE outbox SET state='unknown' WHERE kind='result' AND part=1").run();
  assert.match(taskStatus(f.store, task), /发送结果不明/);
  assert.equal(evidenceBrief({ version: 1, runId: 'run', state: 'finished', truncated: false, items: [], git: { status: 'unchanged', before: 'same', after: 'same' } }), '');
});

test('latest task is scoped to its owner and topic even after many newer tasks elsewhere', t => {
  const f = fixture(t);
  const scoped = (key: string, scope: string, owner = 'alice') => ({ ...message(key, 'task', owner),
    envelope: { version: 1 as const, type: 'text', kind: 'instruction' as const, scopeKey: scope, materials: [], limitations: [] } });
  f.engine.accept(scoped('original', 'topic-one'));
  for (let n = 0; n < 11; n++) f.engine.accept(scoped(`other-${n}`, 'topic-two'));
  f.engine.accept(scoped('other-owner', 'topic-one', 'bob'));
  f.engine.accept({ ...scoped('query', 'topic-one'), text: '/task' });
  const reply = String(f.store.db.prepare("SELECT content FROM outbox WHERE inboxKey='query' AND kind='result'").get()?.content);
  assert.match(reply, new RegExp(f.store.get('original')!.taskId!));
  assert.doesNotMatch(reply, new RegExp(f.store.get('other-owner')!.taskId!));
});

const gate = () => { let release!:()=>void; const promise=new Promise<void>(r=>{release=r;}); return {promise,release}; };
test('a background task title does not delay the result or cause a late rewrite',async t=>{
  const dir=mkdtempSync(join(tmpdir(),'namo-title-')),store=new Store(join(dir,'db')),first=gate();let finish!:(value:RunResult)=>void;
  const calls:string[]=[],cards:any[]=[];
  const runtime:Runtime={persistent:true,run(r){return new Promise((resolve,reject)=>{finish=resolve;r.signal.addEventListener('abort',()=>reject(new RuntimeError('receiver_detached')),{once:true});});},async summarizeTitle(input){calls.push(input.phase);if(input.phase==='task')await first.promise;return input.phase==='task'?'整理项目文档':'文档已更新';}};
  const parsed=parseConfig({dataDir:dir,concurrency:2,codex:{dailyTurnLimit:3},feishu:{cards:true,allowedUserIds:['alice']}},join(dir,'config.json'));
  const engine=new Engine(store,runtime,{async send(_c,_text,id){return id;},async sendCard(_c,card,id){cards.push(card);return id;}},
    {dataDir:dir,concurrency:2,codex:parsed.codex,feishu:parsed.feishu});
  (engine as unknown as {modelCatalog:unknown}).modelCatalog={models:[{id:'gpt-6-luna'}],start(){},async stop(){},async refresh(){}};
  t.after(async()=>{first.release();await engine.stop();store.close();rmSync(dir,{recursive:true,force:true});});
  engine.start();engine.accept(message('title-task','整理项目文档'));await waitFor(()=>calls.includes('task')&&typeof finish==='function');
  finish({text:'**完成**\n> [!NOTE] 已处理并验证所有项目文档',threadId:'thread',turnId:'turn'});
  await waitFor(()=>store.get('title-task')?.state==='replied');assert.equal(calls.includes('result'),false);
  first.release();const id=store.get('title-task')!.taskId!;
  await waitFor(()=>savedTitle(store,id,'task')==='整理项目文档');
  const quota=store.db.prepare('SELECT value FROM settings WHERE key=?').get(`daily-turns:${new Date().toISOString().slice(0,10)}`);
  assert.equal(Number(quota?.value),2);assert.deepEqual(calls,['task']);assert.ok(cards.length>0);
  assert.match(JSON.stringify(cards.at(-1)),/整理项目文档/);
});

test('failed title generation retains the fallback without retry',async t=>{
  const dir=mkdtempSync(join(tmpdir(),'namo-title-fail-')),store=new Store(join(dir,'db'));let finish!:(value:RunResult)=>void,calls=0;
  const runtime:Runtime={persistent:true,run(r){return new Promise((resolve,reject)=>{finish=resolve;r.signal.addEventListener('abort',()=>reject(new RuntimeError('receiver_detached')),{once:true});});},async summarizeTitle(){calls++;throw Error('model unavailable');}};
  const parsed=parseConfig({dataDir:dir,concurrency:2,codex:{dailyTurnLimit:2},feishu:{cards:true,allowedUserIds:['alice']}},join(dir,'config.json'));
  const engine=new Engine(store,runtime,{async send(_c,_text,id){return id;},async sendCard(_c,_card,id){return id;}},{dataDir:dir,concurrency:2,codex:parsed.codex,feishu:parsed.feishu});
  (engine as unknown as {modelCatalog:unknown}).modelCatalog={models:[{id:'gpt-6-luna'}],start(){},async stop(){},async refresh(){}};
  t.after(async()=>{await engine.stop();store.close();rmSync(dir,{recursive:true,force:true});});
  engine.start();engine.accept(message('title-fail','整理报告'));await waitFor(()=>calls===1&&typeof finish==='function');const id=store.get('title-fail')!.taskId!;
  await waitFor(()=>JSON.parse(String(store.db.prepare('SELECT value FROM settings WHERE key=?').get(titleJobKey(id,'task'))?.value)).state==='failed');
  assert.equal(JSON.parse(String(store.db.prepare('SELECT value FROM settings WHERE key=?').get(titleJobKey(id,'task'))?.value)).state,'failed');
  finish({text:'完成报告',threadId:'thread',turnId:'turn'});await waitFor(()=>store.get('title-fail')?.state==='replied');
  await new Promise(resolve=>setTimeout(resolve,350));assert.equal(calls,1);assert.equal(savedTitle(store,id,'task'),undefined);
});

test('a queued foreground task preempts a background title when capacity is full',async t=>{
  const dir=mkdtempSync(join(tmpdir(),'namo-title-preempt-')),store=new Store(join(dir,'db'));const starts:string[]=[];let titleAborted=false;
  const runtime:Runtime={persistent:true,run(r){starts.push(r.taskId!);return new Promise((_resolve,reject)=>r.signal.addEventListener('abort',()=>reject(new RuntimeError('receiver_detached')),{once:true}));},
    summarizeTitle(_input,signal){return new Promise((_resolve,reject)=>signal.addEventListener('abort',()=>{titleAborted=true;reject(Error('cancelled'));},{once:true}));}};
  const parsed=parseConfig({dataDir:dir,concurrency:2,feishu:{cards:true,allowedUserIds:['alice']}},join(dir,'config.json'));
  const engine=new Engine(store,runtime,{async send(_c,_text,id){return id;}},{dataDir:dir,concurrency:2,codex:parsed.codex,feishu:parsed.feishu});
  (engine as unknown as {modelCatalog:unknown}).modelCatalog={models:[{id:'gpt-6-luna'}],start(){},async stop(){},async refresh(){}};
  t.after(async()=>{await engine.stop();store.close();rmSync(dir,{recursive:true,force:true});});
  engine.start();engine.accept(message('first-title','先处理这件事'));await waitFor(()=>starts.length===1&&!!store.db.prepare("SELECT 1 FROM settings WHERE key LIKE 'title-summary:%' AND json_extract(value,'$.state')='running'").get());
  engine.accept({...message('second-title','处理第二件事'),chatKey:'other',chatId:'other'});await waitFor(()=>titleAborted&&starts.length===2);
  const id=store.get('first-title')!.taskId!;assert.equal(JSON.parse(String(store.db.prepare('SELECT value FROM settings WHERE key=?').get(titleJobKey(id,'task'))?.value)).state,'failed');
});

test('a queued task retains its title request until it starts',async t=>{
  const dir=mkdtempSync(join(tmpdir(),'namo-title-queued-')),store=new Store(join(dir,'db'));let calls=0;
  store.enqueue(message('queued-title','整理报告'));const task=new Tasks(store).create(store.get('queued-title')!,{cwd:dir,policyHash:'p'});enqueueTitle(store,task.id,'task');
  const parsed=parseConfig({dataDir:dir,concurrency:2,feishu:{cards:true,allowedUserIds:['alice']}},join(dir,'config.json'));
  const runtime:Runtime={persistent:true,async run(){return answer;},async summarizeTitle(){calls++;return '整理报告';}};
  const engine=new Engine(store,runtime,{async send(_c,_text,id){return id;}},{dataDir:dir,concurrency:2,codex:parsed.codex,feishu:parsed.feishu});
  const internals=engine as unknown as {modelCatalog:unknown;startTitleSummary:()=>void};internals.modelCatalog={models:[{id:'gpt-6-luna'}],start(){},async stop(){},async refresh(){}};
  t.after(async()=>{await engine.stop();store.close();rmSync(dir,{recursive:true,force:true});});
  internals.startTitleSummary();assert.equal(calls,0);assert.equal(JSON.parse(String(store.db.prepare('SELECT value FROM settings WHERE key=?').get(titleJobKey(task.id,'task'))?.value)).state,'pending');
  store.db.prepare("UPDATE tasks SET state='running' WHERE id=?").run(task.id);internals.startTitleSummary();await waitFor(()=>savedTitle(store,task.id,'task')==='整理报告');assert.equal(calls,1);
});
const progressFeedbackMessage = (key:string):Incoming => ({key,messageId:'om_'+key,chatId:'chat',chatKey:'app:chat',senderId:'owner',text:'do work',
  envelope:{version:1,type:'text',kind:'instruction',scopeKey:'app:chat:thread:root',threadId:'root',materials:[],limitations:[]}});
function progressFeedbackFixture(t:{after(fn:()=>Promise<void>):void},sender:Sender) {
  const dir=mkdtempSync(join(tmpdir(),'namo-progress-')),store=new Store(join(dir,'bot.sqlite'));
  let request:RunRequest|undefined,finish!:(result:RunResult)=>void;
  const runtime:Runtime={run(r){request=r;return new Promise((resolve,reject)=>{finish=resolve;
    r.signal.addEventListener('abort',()=>reject(new RuntimeError('cancelled')),{once:true});});}};
  const engine=new Engine(store,runtime,sender,{dataDir:dir,concurrency:1,feishu:{cards:true,progressIntervalMs:0}});
  t.after(async()=>{await engine.stop();store.close();rmSync(dir,{recursive:true,force:true});});
  return {dir,store,engine,request:()=>request,finish:()=>finish({text:'final answer',threadId:'thread',turnId:'turn'})};
}

test('default first feedback is 200ms; cold execution and a pending reaction do not block it',async t=>{
  const reaction=gate();let cards=0,reactions=0;
  t.after(async()=>{reaction.release();});
  const f=progressFeedbackFixture(t,{async send(){return 'text';},async sendCard(_chat,_card,_uuid,route){
    assert.deepEqual(route,{messageId:'om_first',thread:true});cards++;return 'first-card';},
    async react(){reactions++;await reaction.promise;return 'reaction';}});
  assert.equal(parseConfig({},join(f.dir,'config.json')).feishu.progressDelayMs,200);
  f.engine.start();f.engine.accept(progressFeedbackMessage('first'));
  await waitFor(()=>cards===1);assert.equal(reactions,1);assert.ok(f.request());
  const output=f.store.db.prepare("SELECT sendStartedAt,acceptedAt,createdAt FROM outbox WHERE kind='progress'").get()!;
  assert.ok(Number(output.acceptedAt)>=Number(output.sendStartedAt));
  assert.ok(Number(output.sendStartedAt)>=Number(output.createdAt));
  reaction.release();f.finish();await waitFor(()=>f.store.get('first')?.state==='replied');assert.equal(cards,2);
});

test('a result is sent during a progress write and the original card then shows completion',async t=>{
  const patch=gate();const cards:object[]=[],updates:object[]=[],texts:string[]=[];
  t.after(async()=>{patch.release();});
  const f=progressFeedbackFixture(t,{async send(_chat,text){texts.push(text);return 'final';},async sendCard(_chat,card){cards.push(card);return cards.length===1?'live-card':'result-card';},
    async updateCard(id,card){assert.equal(id,'live-card');updates.push(card);if(updates.length===1)await patch.promise;}});
  f.engine.start();f.engine.accept(progressFeedbackMessage('slow-patch'));await waitFor(()=>cards.length===1);
  f.request()!.onProgress?.({id:'step',kind:'commentary',status:'completed',text:'已定位入口，正在检查相关实现。'});
  await f.engine.pump();await waitFor(()=>updates.length===1);
  f.finish();await waitFor(()=>f.store.get('slow-patch')?.state==='replied');
  assert.equal(updates.length,1);assert.equal(cards.length,2);assert.equal(texts.length,0);
  assert.match(JSON.stringify(cards[1]),/final answer/);
  patch.release();await waitFor(()=>updates.length===2);
  assert.match(JSON.stringify(updates[1]),/回复已发出/);assert.doesNotMatch(JSON.stringify(updates[1]),/final answer/);
});

test('a queued task gets readable feedback before the occupied executor is available',async t=>{
  const routes:string[]=[];
  const f=progressFeedbackFixture(t,{async send(){return 'text';},async sendCard(_chat,card,_uuid,route){
    routes.push(route!.messageId);if(route!.messageId==='om_queued')assert.match(JSON.stringify(card),/正在排队|排队中/);return route!.messageId;}});
  f.engine.start();f.engine.accept(progressFeedbackMessage('active'));await waitFor(()=>!!f.request());
  f.engine.accept(progressFeedbackMessage('queued'));await waitFor(()=>routes.includes('om_queued'));
  const queued=f.store.get('queued')!;assert.equal(queued.state,'queued');
  assert.equal(f.store.db.prepare('SELECT COUNT(*) AS n FROM task_runs').get()?.n,1);
  assert.equal(f.store.db.prepare("SELECT COUNT(*) AS n FROM outbox WHERE inboxKey='queued' AND kind='progress'").get()?.n,1);
});

test('wait/resume reuses the original progress intent, including a wait before the first card',async t=>{
  for(const sent of [false,true])await t.test(String(sent),t=>{
    const dir=mkdtempSync(join(tmpdir(),'namo-progress-resume-')),store=new Store(join(dir,'db'));
    t.after(()=>{store.close();rmSync(dir,{recursive:true,force:true});});
    store.enqueue(progressFeedbackMessage('original'));
    const tasks=new Tasks(store),task=tasks.create(store.get('original')!,{cwd:dir,policyHash:'policy'});
    store.addOutput('original','progress','已收到');
    const output=store.nextOutput()!;
    if(sent){store.sending(output.id);store.sent(output.id,'original-live-card');}
    else store.db.prepare("UPDATE outbox SET state='deferred' WHERE id=?").run(output.id);
    const run=tasks.start(task);tasks.saveRun(run,'thread','turn');
    const waits=new Waits(store),request={threadId:'thread',turnId:'turn',callId:'question',question:'请选择'};
    const id=waits.request(task.id,run,request);waits.park(task,run,{...request,id});tasks.progress();
    assert.equal(store.db.prepare('SELECT state FROM outbox WHERE id=?').get(output.id)?.state,sent?'sent':'suppressed');
    const reply=progressFeedbackMessage('reply');store.enqueue(reply);waits.answer(waits.get(id)!,reply,'继续');
    tasks.start(tasks.get(task.id)!);tasks.progress(Date.now()+1000);
    const original=store.db.prepare('SELECT * FROM outbox WHERE id=?').get(output.id)!;
    assert.equal(original.state,sent?'sent':'pending');
    assert.equal(original.platformId,sent?'original-live-card':null);
    assert.equal(store.db.prepare("SELECT COUNT(*) AS n FROM outbox WHERE kind='progress'").get()?.n,1);
    assert.deepEqual(JSON.parse(String(original.route)),{messageId:'om_original',thread:true});
  });
});

function replyFormatFixture(t:any){
  const dir=mkdtempSync(join(tmpdir(),'namo-format-')),store=new Store(join(dir,'db'));
  t.after(()=>{store.close();rmSync(dir,{recursive:true,force:true});});
  store.enqueue({key:'m',messageId:'original',chatId:'chat',chatKey:'chat',senderId:'alice',text:'do work'});
  const tasks=new Tasks(store),task=tasks.create(store.get('m')!,{cwd:dir,policyHash:'policy'}),run=tasks.start(task);
  return {dir,store,tasks,task,run};
}

test('Markdown replies use rich posts or native tables on first send and after persisted preparation',async t=>{
  for(const prepared of [false,true])for(const answer of ['> quotation','_italic_','~~removed~~','| A | B |\n| --- | --- |\n| 1 | 2 |']){
    await t.test(`${prepared?'prepared':'fresh'} ${answer.slice(0,12)}`,async t=>{
      const f=replyFormatFixture(t),posts:object[]=[],texts:string[]=[],cards:object[]=[];f.tasks.finish(f.task,f.run,answer);
      if(prepared)new Cards(f.store).prepare(f.store.nextOutput()!);
      const engine=new Engine(f.store,{async run(){throw Error('must not rerun');}}, {
        async send(_c,text,id){texts.push(text);return id;},async sendPost(_c,post,id){posts.push(post);return id;},
        async sendCard(_c,card,id){cards.push(card);return id;},
      },{dataDir:f.dir,concurrency:1,feishu:{cards:true}});
      try {
        engine.start();await waitFor(()=>f.store.get('m')?.state==='replied');
        if (answer.startsWith('|')) {
          assert.equal(cards.length, 1);
          assert.match(JSON.stringify(cards[0]), /"tag":"table"/);
          assert.equal(posts.length, 0);
        } else {
          assert.equal(posts.length, 1);
          assert.equal(cards.length, 0);
        }
        assert.deepEqual(texts,[]);
        assert.equal(f.store.db.prepare("SELECT content FROM output_sources WHERE kind='result'").get()?.content,answer);
      }finally{await engine.stop();}
    });
  }
});

test('format rejection allows exactly one plain fallback; ambiguous sends are never retried',async t=>{
  for(const unknown of [false,true])await t.test(String(unknown),async t=>{
    const f=replyFormatFixture(t);f.tasks.finish(f.task,f.run,'**bold**');new Cards(f.store).prepare(f.store.nextOutput()!);
    let posts=0,texts=0;const engine=new Engine(f.store,{async run(){throw Error('must not rerun');}}, {
      async send(_c,_text,id){texts++;return id;},async sendPost(){posts++;throw new SendError(unknown,unknown?'timeout':'feishu_230099');},
      async sendCard(){throw Error('unexpected card');},
    },{dataDir:f.dir,concurrency:1,feishu:{cards:true}});
    try {engine.start();await waitFor(()=>['replied','delivery_unknown'].includes(f.store.get('m')!.state));
      assert.equal(posts,1);assert.equal(texts,unknown?0:1);assert.equal(f.store.get('m')?.state,unknown?'delivery_unknown':'replied');
    }finally{await engine.stop();}
  });
});

test('result cards use the code-capable component and degrade unsupported blocks without altering stored answers',t=>{
  const f=replyFormatFixture(t),answer='# Heading\n> quote\n\n| A | B |\n| --- | --- |\n| 1 | 2 |\n\n```ts\nconst x = 1;\n```';
  const card=renderTaskCard(f.task,answer,'result',0) as any;
  assert.equal(card.schema,'2.0');assert.equal(card.body.elements[0].tag,'markdown');assert.equal(card.config.update_multi,true);
  const rendered=cardMarkdown(answer);assert.match(rendered,/\*\*Heading\*\*/);assert.match(rendered,/```(?:text)?\n\| A/);
  assert.match(rendered,/```ts\nconst x = 1;/);assert.doesNotMatch(rendered,/^# Heading/m);
  assert.doesNotMatch(cardMarkdown('<at user_id="all">all</at> ![x](https://example.com/a.png) [bad](javascript:alert)'),/<at|!\[x\]|javascript:/);
  for(const value of ['> quote','_italic_','*italic*','~~strike~~','|a|b|\n|---|---|'])assert.equal(hasMarkdown(value),true);
  assert.equal(cardMarkdown('# C#'),'**C#**');assert.equal(cardMarkdown('# C# ###'),'**C#**');
  assert.match(cardMarkdown('| one |\n| --- |\n| value |'),/^```text\n/);
});

test('Feishu displays prose HTML breaks as lines while keeping code examples literal',()=>{
  const answer='**更新链接**：[README.md](https://github.com/dofy/awesome-fun-skills) ·<br>[README.zh-CN.md](https://github.com/dofy/awesome-fun-skills)';
  for(const rendered of [resultMarkdown(answer),cardMarkdown(answer),(richPost(answer) as any).zh_cn.content[0][0].text]){
    assert.match(rendered,/README\.md\]\(https:\/\/github\.com\/dofy\/awesome-fun-skills\) ·\n\[README\.zh-CN\.md/);
    assert.doesNotMatch(rendered,/<br>|&lt;br&gt;/);
  }
  assert.equal(plainMessage('第一行<BR />第二行'),'第一行\n第二行');
  assert.equal(resultMarkdown('`<br>`\n```html\n<br>\n```\n\\<br>'), '`&lt;br>`\n```html\n&lt;br>\n```\n\\&lt;br>');
});

test('split code fences retain their marker and length and do not swallow following prose',()=>{
  for(const fence of ['~~~','````']){
    const source=`${fence}js\n${'const x = 1;\n'.repeat(220)}${fence}\n# After`;
    const chunks=splitDisplay(source);let prefix='';
    for(const chunk of chunks){const continuation=openFence(prefix),post=richPost(chunk,continuation??false) as any;
      const rendered=post.zh_cn.content[0][0].text;if(continuation)assert.ok(rendered.startsWith(fence+'\n'));
      assert.equal(openFence(rendered),undefined);prefix+=chunk;
      if(chunk.includes('# After'))assert.ok(rendered.endsWith('# After'));
    }assert.equal(chunks.join(''),source);
  }
});

test('viewing details repeatedly does not stop shared progress updates or repeat final delivery',async t=>{
  const f=replyFormatFixture(t);f.store.addOutput('m','progress','started');const output=f.store.nextOutput()!,cards=new Cards(f.store);
  const initial=cards.prepare(output) as any;assert.equal(initial.config.update_multi,true);f.store.sending(output.id);f.store.sent(output.id,'card-id');
  const token=f.store.db.prepare("SELECT token FROM card_actions WHERE action='details'").get()!.token;
  const event={operator:{open_id:'alice'},context:{open_chat_id:'chat',open_message_id:'card-id'},action:{value:{namo:String(token)}}};
  // Simulate a progress card sent before the text-link layout shipped.
  initial.body.elements = [initial.body.elements[0], ...['查看执行记录','停止任务'].map(label=>({
    tag:'button',text:{tag:'plain_text',content:label},type:'default',
  }))];
  f.store.db.prepare('UPDATE outbox SET payload=? WHERE id=?').run(JSON.stringify(initial),output.id);
  const patches:any[]=[];const feedback=new Feedback(f.store,{async send(){throw Error('no new card');},async updateCard(id,card){assert.equal(id,'card-id');patches.push(card);}});
  await feedback.tick({cadenceMs:0,heartbeatMs:0});cards.accept(event);cards.accept(event);
  f.store.db.prepare('UPDATE tasks SET startedAt=startedAt-5000 WHERE id=?').run(f.task.id);
  await feedback.tick({cadenceMs:0,heartbeatMs:0});assert.equal(patches.length,2);assert.notDeepEqual(patches[0],patches[1]);
  f.tasks.finish(f.task,f.run,'done');
  const result = f.store.db.prepare("SELECT * FROM outbox WHERE kind='result'").get() as unknown as Outbox;
  f.store.sending(result.id);
  const prepared = cards.prepareResult(result);
  assert.match(prepared.payload!, /done/);
  f.store.sent(result.id, 'result-id');
  await feedback.tick({cadenceMs:0,heartbeatMs:0});
  assert.equal(patches.length,3);for(const patch of patches)assert.equal(patch.config.update_multi,true);
  for(const patch of patches){
    const last=patch.body.elements.at(-1);
    assert.equal(last.tag,'column_set');
    const [column]=last.columns, [button]=column.elements;
    assert.equal(column.width,'auto');assert.equal(button.type,'primary_text');
    assert.deepEqual(button.behaviors,[{type:'callback',value:{namo:token}}]);
    assert.doesNotMatch(JSON.stringify(patch),/停止任务/);
  }
  assert.match(JSON.stringify(patches[2]), /回复已发出/);
  assert.doesNotMatch(JSON.stringify(patches[2]), /done/);
  assert.equal(f.store.db.prepare("SELECT COUNT(*) n FROM outbox WHERE kind LIKE 'card-status:%'").get()?.n,1);
  assert.equal(f.store.db.prepare("SELECT COUNT(*) n FROM outbox WHERE kind='result'").get()?.n,1);
});

test('task list keeps each command on its status line and colors statuses in a card',async t=>{
  const f=fixture(t),m=message('original');f.store.enqueue(m);
  const task=f.tasks.create(f.store.get(m.key)!,{cwd:'/tmp',policyHash:'test'});
  f.store.db.prepare("UPDATE tasks SET state='succeeded' WHERE id=?").run(task.id);
  f.engine.start();f.engine.accept(message('list-command','/tasks'));
  await waitFor(()=>f.store.get('list-command')?.state==='replied');
  const source=String(f.store.db.prepare("SELECT content FROM outbox WHERE inboxKey='list-command' AND kind='result'").get()?.content);
  assert.equal(source,`已完成 · \`/task ${task.id}\``);
  const card=f.cards.at(-1);assert.equal(card.body.elements[0].tag,'markdown');
  assert.equal(card.body.elements[0].content,`<font color='green'>已完成</font> · \`/task ${task.id}\``);
});

test('task list colors only strictly validated host-generated rows', async()=>{
  const {renderTaskListCard}=await import('../src/cards.js');
  const rows="排队中 · alpha · `/task N-AAAAAAAAAAAA`\n未完成 · `/task N-BBBBBBBBBBBB`\n等待你补充 · `/task N-CCCCCCCCCCCC`";
  const card=renderTaskListCard(rows) as any;
  assert.match(card.body.elements[0].content,/<font color='blue'>排队中<\/font>/);
  assert.match(card.body.elements[0].content,/<font color='red'>未完成<\/font>/);
  assert.match(card.body.elements[0].content,/<font color='orange'>等待你补充<\/font>/);
  assert.equal(renderTaskListCard("已完成 · <at user_id='all'> · `/task N-AAAAAAAAAAAA`"),undefined);
});

test('rejected task list card falls back to one compact plain reply',async t=>{
  const f=fixture(t),m=message('seed');f.store.enqueue(m);
  const task=f.tasks.create(f.store.get(m.key)!,{cwd:'/tmp',policyHash:'test'});
  f.store.db.prepare("UPDATE tasks SET state='succeeded' WHERE id=?").run(task.id);
  const texts:string[]=[];let cards=0;
  const engine=new Engine(f.store,{async run(){throw Error('unexpected');}},{
    async send(_chat,text,id){texts.push(text);return id;},
    async sendCard(){cards++;throw new SendError(false,'feishu_230099');},
  },{dataDir:'/tmp',concurrency:1,feishu:{cards:false}});
  try {
    engine.start();engine.accept(message('fallback-list','/tasks'));
    await waitFor(()=>f.store.get('fallback-list')?.state==='replied');
    assert.equal(cards,1);assert.deepEqual(texts,[`已完成 · /task ${task.id}`]);
  } finally {await engine.stop();}
});


test('v2 result Markdown styles review labels and preserves code without interpreting it as prose',()=>{
  const source='已核对的要点：\n- **权限链**：`adminProcedure`\n\nBase: `abc123`\nHead：`def456`\n\n```text\nBase: literal\n# literal\n```';
  const rendered=resultMarkdown(source);
  assert.match(rendered,/\*\*已核对的要点：\*\*/);assert.match(rendered,/\*\*Base:\*\* `abc123`/);assert.match(rendered,/\*\*Head：\*\* `def456`/);
  assert.match(rendered,/```text\nBase: literal\n# literal\n```/);
  assert.match(rendered,/`adminProcedure`/);
  assert.doesNotMatch(resultMarkdown('<at id=all>all</at> ![image](https://x) [bad](javascript:alert)'),/<at|!\[image\]|javascript:/);
});

test('v2 result controls preserve the authorized callback token',t=>{
  const f=replyFormatFixture(t);
  const card=renderTaskCard(f.task,'**Result**: `code`','result',0,[{action:'details',token:'opaque-test-token'}]) as any;
  assert.equal(card.schema,'2.0');assert.equal(card.elements,undefined);
  const column=card.body.elements.at(-1).columns[0], [button]=column.elements;
  assert.equal(column.width,'auto');assert.equal(button.type,'primary_text');assert.equal(button.size,'tiny');
  assert.deepEqual(button.behaviors,[{type:'callback',value:{namo:'opaque-test-token'}}]);
  assert.equal(button.value,undefined);assert.ok(!card.body.elements.some((e:any)=>e.tag==='action'));
});

test('/session command renders task context without invoking a model or changing the binding', t => {
  const f = fixture(t, { async run() { throw new Error('session listing must not invoke a model'); } });
  f.store.enqueue(message('session-seed', '优化手机端设置卡片'));
  const task = f.tasks.create(f.store.get('session-seed')!, { cwd: tmpdir(), policyHash: 'policy' });
  f.engine.accept(message('session-list-command', '/session'));
  const output = f.store.db.prepare("SELECT content FROM outbox WHERE inboxKey='session-list-command' AND kind='result'").get();
  assert.match(String(output?.content), /优化手机端设置卡片 · 当前会话/);
  assert.ok(String(output?.content).includes(`会话编号：${task.workstreamId}`));
  assert.equal(f.tasks.binding(message('check'))?.id, task.workstreamId);
  assert.equal(f.tasks.list(message('check')).length, 1);
});
