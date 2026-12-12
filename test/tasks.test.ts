import { storeFixture, waitFor } from './helpers.js';
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { mkdtempSync, mkdirSync, readFileSync, realpathSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import { Store, type Incoming } from '../src/store.js';
import { Engine, pathsOverlap } from '../src/engine.js';
import { Tasks, toolSessionKey } from '../src/tasks.js';
import { RuntimeError, type RunRequest, type Runtime } from '../src/runtime.js';
import { type MaterialDescriptor, type MaterialExpansion, type MaterialNode, type MaterialReadAdapter } from '../src/materials.js';
import { stageTaskFiles, taskMaterials, type TaskMaterialLimits } from '../src/task-materials.js';

const wait = (condition: () => boolean, timeoutMs = 6000) => waitFor(condition, timeoutMs);
function msg(key: string, text = '开发任务', scope = 'chat', owner = 'alice'): Incoming {
  return { key, messageId: key, chatKey: 'chat', chatId: 'chat', senderId: owner, text,
    envelope: { version: 1, type: 'text', kind: 'instruction', scopeKey: scope, materials: [], limitations: [] } };
}
const result = { text: 'answer', threadId: 'thread', turnId: 'turn' };

test('new directory configuration refreshes the native session in the same workstream and retains historical snapshots',t=>{
  const {store}=storeFixture(t,'namo-directory-context-'),tasks=new Tasks(store);
  store.enqueue(msg('old'));const old=tasks.create(store.get('old')!,{cwd:'/old/project',policyHash:'old'});
  store.saveThread(tasks.sessionKey(old),'old-native-session');
  store.db.prepare("UPDATE tasks SET state='succeeded',finishedAt=? WHERE id=?").run(Date.now(),old.id);
  store.enqueue(msg('new'));const next=tasks.create(store.get('new')!,{cwd:'/namo/scratch',directories:['/shared/source'],policyHash:'new'});
  assert.equal(next.workstreamId,old.workstreamId);assert.equal(tasks.thread(next),undefined);assert.equal(Object.hasOwn(next,'project'),false);
  assert.deepEqual(tasks.directories(next),['/namo/scratch','/shared/source']);assert.deepEqual(tasks.directories(old),['/old/project']);
  assert.equal(tasks.refreshContext(next).length,1);assert.equal(tasks.get(old.id)?.cwd,'/old/project');
});
test('Codex tool sessions refresh when host capabilities change', t => {
  const {store}=storeFixture(t,'namo-tool-session-'),tasks=new Tasks(store);
  store.enqueue(msg('tool-session'));
  const task=tasks.create(store.get('tool-session')!,{cwd:'/namo/project',policyHash:'same'});
  const thread='old-tool-session',previous={github:false,browser:false};
  store.saveThread(tasks.sessionKey(task),thread);
  store.db.prepare('INSERT INTO settings(key,value) VALUES(?,?)').run(toolSessionKey(thread,previous),'1');
  tasks.upgradeToolSession(task,previous);
  assert.equal(tasks.thread(task),thread);
  tasks.upgradeToolSession(task,{github:true,browser:false});
  assert.equal(tasks.thread(task),undefined);
  assert.ok(store.db.prepare('SELECT 1 FROM settings WHERE key=?').get(tasks.refreshKey(task)));
});

test('host instruction migration refreshes once without touching the isolated session', t => {
  const {store}=storeFixture(t,'namo-host-instructions-'),tasks=new Tasks(store);
  store.enqueue(msg('host-old'));
  const old=tasks.create(store.get('host-old')!,{cwd:'/namo/project',policyHash:'same'});
  const hostKey=tasks.sessionKey(old,true),isolatedKey=tasks.sessionKey(old);
  store.saveThread(hostKey,'old-host-thread');store.saveThread(isolatedKey,'isolated-thread');
  store.db.prepare("UPDATE tasks SET state='succeeded',finishedAt=? WHERE id=?").run(Date.now(),old.id);
  store.enqueue(msg('host-new'));
  const next=tasks.create(store.get('host-new')!,{cwd:'/namo/project',policyHash:'same'});
  assert.equal(tasks.ensureHostInstructions(next,'git-cli-v1'),true);
  assert.equal(store.thread(hostKey),undefined);
  assert.equal(store.thread(isolatedKey),'isolated-thread');
  assert.equal(tasks.refreshContext(next,true).length,1);
  store.saveThread(hostKey,'new-host-thread');
  assert.equal(tasks.ensureHostInstructions(next,'git-cli-v1'),false);
  assert.equal(store.thread(hostKey),'new-host-thread');
  tasks.finishRefresh(next,true);
  assert.equal(tasks.refreshContext(next,true).length,0);
});
function setup(t: { after: (fn: () => void | Promise<void>) => void }, runtime?: Runtime, projects = false) {
  const dir = realpathSync(mkdtempSync(join(tmpdir(), 'namo-tasks-')));
  for (const p of ['one', 'two']) mkdirSync(join(dir, p));
  const store = new Store(join(dir, 'bot.sqlite')); const tasks = new Tasks(store); const prompts: string[] = [];
  const codex = { bin: 'codex', home: join(dir, 'auth'), timeoutMs: 10_000, sandbox: 'workspace-write' as const,
    directories:projects?[join(dir,'one'),join(dir,'two')]:[] };
  const config = { dataDir: dir, concurrency: 3, codex };
  const engine = new Engine(store, runtime ?? { async run(r) { prompts.push(r.prompt); r.onThread('thread'); r.onTurn('turn'); return result; } },
    { async send(_c, _t, uuid) { return uuid; } }, config);
  t.after(async () => { await engine.stop(); store.close(); rmSync(dir, { recursive: true, force: true }); });
  return { dir, store, tasks, engine, prompts, config };
}

test('future schema is refused before any schema changes', t => {
  const dir = mkdtempSync(join(tmpdir(), 'namo-version-')); t.after(() => rmSync(dir, { recursive: true, force: true }));
  const file = join(dir, 'future.sqlite'); const db = new DatabaseSync(file); db.exec('PRAGMA user_version=99'); db.close();
  assert.throws(() => new Store(file), /数据库版本较新/);
  const check = new DatabaseSync(file, { readOnly: true });
  assert.equal(check.prepare("SELECT COUNT(*) AS n FROM sqlite_master WHERE type='table'").get()?.n, 0); check.close();
});

test('materials wait without inference, keep ownership and scope, and join one explicit task', async t => {
  const { store, tasks, engine, prompts } = setup(t); engine.start();
  engine.accept(msg('material', '/material 参考：不要修改接口'));
  engine.accept(msg('other', '/material 另一话题', 'other-topic'));
  engine.accept(msg('bob', '/material 别人的材料', 'chat', 'bob'));
  assert.equal(prompts.length, 0); assert.equal(store.get('material')?.state, 'material');
  engine.accept(msg('run', '/run 根据材料修复 UI'));
  await wait(() => tasks.list(msg('x'))[0]?.state === 'succeeded');
  assert.equal(prompts.length, 1); const input = JSON.parse(prompts[0]);
  assert.deepEqual(input.messages.map((m: { role: string }) => m.role), ['instruction', 'material']);
  assert.match(prompts[0], /不要修改接口/); assert.doesNotMatch(prompts[0], /另一话题|别人的材料/);
  assert.equal(store.get('material')?.state, 'linked'); assert.equal(store.get('other')?.state, 'material');
});

function upload(key: string, type = 'sticker', scope = 'chat'): Incoming {
  const m = msg(key, '', scope);
  Object.assign(m.envelope!, { kind: 'material', type, chatType: 'p2p', materials: [{ type }] });
  return m;
}

test('idle direct uploads produce one contextual reply and remain available for explicit follow-up', async t => {
  const requests: RunRequest[] = [];
  const f = setup(t, { async run(r) {
    requests.push(r);
    r.onThread(r.materialReply ? 'ephemeral' : 'ordinary-thread');
    return result;
  } });
  f.engine.start();
  f.engine.accept(msg('prior', '聊聊周末的野餐'));
  await wait(() => f.store.get('prior')?.state === 'replied');
  f.engine.accept(upload('first'));
  f.engine.accept(upload('second'));
  f.engine.accept(upload('other-topic', 'file', 'another-topic'));
  f.store.db.prepare('UPDATE inbox SET createdAt=createdAt-21000 WHERE key=?').run('first');
  await f.engine.pump();
  assert.equal(requests.length, 1);
  f.store.db.prepare('UPDATE inbox SET createdAt=createdAt-21000 WHERE key=?').run('second');
  await wait(() => f.store.get('material-reply:second')?.state === 'replied');
  const preview = requests[1], prompt = JSON.parse(preview.prompt);
  assert.equal(preview.materialReply, true);
  assert.equal(preview.threadId, undefined);
  assert.equal(prompt.output_delivery, undefined);
  assert.deepEqual(prompt.material_context.map((m:MaterialExpansion) => m.source.messageId), ['first','second']);
  assert.deepEqual(prompt.task.recent_conversation, [{request:'聊聊周末的野餐',reply:'answer'}]);
  assert.equal(f.tasks.thread(f.tasks.get(f.store.get('prior')!.taskId!)!), 'ordinary-thread');
  const outputs = f.store.db.prepare("SELECT kind,route FROM outbox WHERE inboxKey IN ('first','second','material-reply:second')").all();
  assert.deepEqual(outputs.map(row => [row.kind,JSON.parse(String(row.route)).messageId]), [['result','second']]);
  assert.equal(f.store.get('other-topic')?.state, 'material');
  const follow = msg('follow', '数一下刚才发了几个表情');
  follow.envelope!.parentId = 'second';
  f.engine.accept(follow);
  await wait(() => f.store.get('follow')?.state === 'replied');
  assert.equal(requests[2].materialReply, false);
  assert.equal(f.store.get('first')?.taskId, f.store.get('follow')?.taskId);
  assert.equal(f.store.get('second')?.state, 'linked');
  assert.equal(f.store.db.prepare("SELECT COUNT(*) AS n FROM tasks WHERE inboxKey LIKE 'material-reply:%'").get()?.n, 1);
});

test('an explicit instruction during the grace period consumes the upload without an automatic reply', async t => {
  const f = setup(t);
  f.engine.accept(upload('image', 'image'));
  f.engine.accept(msg('instruction', '看看这张图片'));
  f.store.db.prepare('UPDATE inbox SET createdAt=createdAt-21000 WHERE key=?').run('image');
  f.engine.start();
  await wait(() => f.store.get('instruction')?.state === 'replied');
  assert.equal(f.prompts.length, 1);
  assert.equal(f.store.get('image')?.state, 'linked');
  assert.equal(f.store.get('material-reply:image'), undefined);
});

test('expired materials are retained and produce one notice without opening a task', t => {
  const { store, tasks, engine } = setup(t); engine.accept(msg('m', '/material /cancel'));
  store.db.prepare('UPDATE inbox SET materialUntil=0 WHERE key=?').run('m'); tasks.expireMaterials(); tasks.expireMaterials();
  assert.equal(store.get('m')?.state, 'material_expired'); assert.equal(tasks.list(msg('x')).length, 0);
  assert.equal(store.db.prepare("SELECT COUNT(*) AS n FROM outbox WHERE inboxKey='m' AND kind='notice'").get()?.n, 1);
});

test('unmentioned group attachments stage and expire without responding even when quoting another message', t => {
  const { store, tasks, engine, prompts } = setup(t);
  for (const type of ['image', 'file', 'audio', 'media', 'merge_forward']) {
    const input = msg(type, '');
    Object.assign(input.envelope!, { type, chatType: 'group', kind: 'material', parentId: 'another-message', materials: [{ type }] });
    assert.equal(engine.accept(input), true);
    assert.equal(store.get(input.key)?.state, 'material');
  }
  store.db.exec("UPDATE inbox SET materialUntil=0 WHERE state='material'");
  tasks.expireMaterials();
  assert.equal(store.db.prepare("SELECT COUNT(*) AS n FROM inbox WHERE state='material_expired'").get()?.n, 5);
  assert.equal(store.db.prepare('SELECT COUNT(*) AS n FROM outbox').get()?.n, 0);
  assert.equal(prompts.length, 0);
});

test('excess unmentioned group materials do not send a capacity notice', t => {
  const { store, engine } = setup(t);
  for (let index = 0; index <= 30; index++) {
    const input = msg(`image-${index}`, '');
    Object.assign(input.envelope!, { type: 'image', chatType: 'group', kind: 'material', materials: [{ type: 'image' }] });
    assert.equal(engine.accept(input), true);
  }
  assert.equal(store.get('image-30')?.state, 'material_expired');
  assert.equal(store.db.prepare("SELECT COUNT(*) AS n FROM inbox WHERE state='material'").get()?.n, 30);
  assert.equal(store.db.prepare('SELECT COUNT(*) AS n FROM outbox').get()?.n, 0);
});

test('replying to a pending material opens a task with that material rather than rejecting the quote', async t => {
  const f = setup(t); f.engine.accept(msg('material', '/material 需求原文'));
  const instruction = msg('instruction', '照此实现'); instruction.envelope!.parentId = 'material';
  f.engine.accept(instruction); f.engine.start(); await wait(() => f.tasks.list(msg('x'))[0]?.state === 'succeeded');
  assert.match(f.prompts[0], /需求原文/); assert.equal(f.store.get('material')?.taskId, f.store.get('instruction')?.taskId);
});

test('topic root links open separate tasks while real references still require ownership', async t => {
  const f = setup(t);
  const root = msg('root', '原任务', 'topic');
  f.engine.accept(root);
  const reply = msg('topic-reply', '审查这个链接', 'topic');
  Object.assign(reply.envelope!, { threadId: 'thread', rootId: 'root', parentId: 'root' });
  f.engine.accept(reply);
  assert.notEqual(f.store.get('root')?.taskId, f.store.get('topic-reply')?.taskId);
  const unknown = msg('unknown-quote', '补充', 'topic');
  Object.assign(unknown.envelope!, { threadId: 'thread', rootId: 'root', parentId: 'unknown' });
  f.engine.accept(unknown);
  assert.equal(f.store.get('unknown-quote')?.taskId, null);
  assert.match(String(f.store.db.prepare("SELECT content FROM outbox WHERE inboxKey=? AND kind='result'").get('unknown-quote')?.content), /未找到本人/);
  f.engine.start();
  await wait(() => f.store.get('topic-reply')?.state === 'replied');
  assert.equal(f.prompts.length, 2);
});

test('queued amendment is part of the same task and duplicate events never append it twice', async t => {
  const { store, tasks, engine, prompts } = setup(t); engine.accept(msg('first'));
  const task = tasks.list(msg('x'))[0]; const amendment = msg('change', `/amend ${task.id} 只修改前端`);
  engine.accept(amendment); assert.equal(engine.accept(amendment), false);
  assert.equal(tasks.get(task.id)?.inputVersion, 2); assert.equal(tasks.list(msg('x')).length, 1);
  assert.equal(store.get('change')?.state, 'linked');
  assert.equal(store.db.prepare("SELECT COUNT(*) n FROM outbox WHERE inboxKey='change'").get()?.n, 0);
  engine.start(); await wait(() => tasks.get(task.id)?.state === 'succeeded');
  assert.equal(prompts.length, 1); assert.match(prompts[0], /只修改前端/);
  assert.equal(store.db.prepare("SELECT dispatch FROM task_messages WHERE inboxKey='change'").get()?.dispatch, 'applied');
});

for (const outcome of ['accepted', 'not_active', 'rejected', 'unknown'] as const) {
  test(`running amendment records ${outcome} and never starts a second model run`, async t => {
    let request: RunRequest | undefined; let complete: ((v: typeof result) => void) | undefined; let calls = 0; const steered: string[] = [];
    const f = setup(t, { run(r) { request = r; calls++; r.onThread('thread'); r.onTurn('turn');
      r.onReady?.({ async steer(text) { steered.push(text); if (outcome === 'unknown') throw new Error('timeout'); return outcome; } });
      return new Promise(resolve => { complete = resolve; }); } });
    f.engine.start(); f.engine.accept(msg('first')); await wait(() => !!request);
    const task = f.tasks.list(msg('x'))[0]; f.engine.accept(msg('change', `/amend ${task.id} 禁止修改后端`));
    await wait(() => f.store.db.prepare("SELECT dispatch FROM task_messages WHERE inboxKey='change'").get()?.dispatch === outcome);
    complete!(result); await wait(() => f.tasks.get(task.id)?.state !== 'running');
    assert.equal(calls, 1); assert.equal(steered.length, 1); assert.match(steered[0], /禁止修改后端/);
    assert.equal(f.tasks.get(task.id)?.state, outcome === 'accepted' ? 'succeeded' : 'needs_attention');
    const outputs=f.store.db.prepare("SELECT kind FROM outbox WHERE inboxKey='change'").all();
    assert.deepEqual(outputs.map(row=>row.kind),outcome==='accepted'?[]:['notice']);
  });
}

test('missing steer capability is visible as unresolved rather than silently consumed', async t => {
  let done: ((v: typeof result) => void) | undefined;
  const f = setup(t, { run() { return new Promise(resolve => { done = resolve; }); } });
  f.engine.start(); f.engine.accept(msg('first')); await wait(() => !!done);
  const task = f.tasks.list(msg('x'))[0]; f.engine.accept(msg('change', `/amend ${task.id} 补充`));
  done!(result); await wait(() => f.tasks.get(task.id)?.state === 'needs_attention');
  assert.equal(f.tasks.revisions(task.id).length, 1);
});

test('running image amendments are rejected visibly without changing the task or steering text alone', async t => {
  let done: ((v:typeof result)=>void)|undefined,steers=0;
  const f=setup(t,{run(r){r.onReady?.({async steer(){steers++;return 'accepted';}});return new Promise(resolve=>{done=resolve;});}});
  f.engine.start();f.engine.accept(msg('first'));await wait(()=>!!done);
  const task=f.tasks.list(msg('x'))[0],amendment=msg('image-change',`/amend ${task.id} 看图片`);
  amendment.envelope!.materials=[{type:'image',resourceKey:'image-key'}];f.engine.accept(amendment);
  assert.equal(f.tasks.get(task.id)?.inputVersion,1);assert.equal(f.store.get(amendment.key)?.taskId,null);
  assert.equal(steers,0);assert.match(String(f.store.db.prepare("SELECT content FROM outbox WHERE inboxKey=? AND kind='result'").get(amendment.key)?.content),/暂不支持追加附件/);
  done!(result);await wait(()=>f.tasks.get(task.id)?.state==='succeeded');
});

test('different chats sharing writable directories serialize even with separate scratch paths', async t => {
 const requests:RunRequest[]=[];const f=setup(t,{async run(r){requests.push(r);await new Promise(resolve=>setTimeout(resolve,20));return result;}},true);
 f.engine.accept(msg('a'));f.engine.accept({...msg('b'),chatKey:'b',chatId:'b',envelope:undefined});
 let concurrent=false;const original=f.tasks.start.bind(f.tasks);f.tasks.start=(task)=>{concurrent ||= !!f.store.db.prepare("SELECT 1 FROM tasks WHERE state='running'").get();return original(task);};
 f.engine.start();await wait(()=>f.store.get('b')?.state==='replied');
 assert.equal(requests.length,2);assert.notEqual(requests[0].cwd,requests[1].cwd);assert.equal(concurrent,false);
 for(const request of requests)assert.ok(request.cwd.startsWith(join(f.dir,'workspaces')));
 assert.ok(pathsOverlap(join(f.dir,'one'),join(f.dir,'one','child')));assert.ok(!pathsOverlap(join(f.dir,'one'),join(f.dir,'one-more')));
});
test('accepted tasks keep a directory snapshot and new tasks see changed configuration',t=>{
 const f=setup(t,undefined,true);f.engine.accept(msg('old'));const old=f.tasks.get(f.store.get('old')!.taskId!)!;
 f.config.codex.directories=[join(f.dir,'two')];f.engine.accept(msg('next'));const next=f.tasks.get(f.store.get('next')!.taskId!)!;
 assert.ok(f.tasks.directories(old).includes(join(f.dir,'one')));assert.ok(!f.tasks.directories(next).includes(join(f.dir,'one')));
 assert.equal(old.cwd,next.cwd);assert.notEqual(old.workstreamId,next.workstreamId);
});
test('staged material stays pinned to the accepted directory configuration',async t=>{
 const f=setup(t,undefined,true);f.engine.accept(msg('material','/material PINNED_CONTENT'));
 f.config.codex.directories=[join(f.dir,'two')];f.engine.accept(msg('next','new instruction'));f.engine.start();
 await wait(()=>f.store.get('next')?.state==='replied');assert.doesNotMatch(f.prompts[0],/PINNED_CONTENT/);assert.equal(f.store.get('material')?.state,'material');
});

test('task references and cancellation require the same verified owner and chat', async t => {
  let started = false;
  const f = setup(t, { run(r) { started = true; return new Promise((_resolve, reject) => r.signal.addEventListener('abort', () => reject(new RuntimeError('cancelled')), { once: true })); } });
  f.engine.start(); f.engine.accept(msg('first')); await wait(() => started); const task = f.tasks.list(msg('x'))[0];
  f.engine.accept(msg('wrong', `/amend ${task.id} 改写目标`, 'chat', 'bob'));
  f.engine.accept(msg('wrong-cancel', `/cancel ${task.id}`, 'chat', 'bob'));
  assert.equal(f.tasks.get(task.id)?.state, 'running'); assert.equal(f.tasks.get(task.id)?.inputVersion, 1);
  const quoted = msg('quoted', '补充'); quoted.envelope!.parentId = 'first';
  f.engine.accept(quoted); assert.equal(f.tasks.get(task.id)?.inputVersion, 2);
  f.engine.accept(msg('stop', `/cancel ${task.id}`)); await wait(() => f.tasks.get(task.id)?.state === 'cancelled');
});

test('topics and new workstreams isolate sessions, explicit same-owner continuation resumes one', async t => {
  const threads: (string | undefined)[] = [];
  const f = setup(t, { async run(r) { threads.push(r.threadId); const threadId = r.threadId ?? `thread-${threads.length}`; r.onThread(threadId); return { ...result, threadId }; } });
  f.engine.start(); f.engine.accept(msg('a', '任务', 'topic-a')); await wait(() => f.tasks.list(msg('x'))[0]?.state === 'succeeded');
  const first = f.tasks.list(msg('x'))[0];
  f.engine.accept(msg('b', '任务', 'topic-b')); await wait(() => f.tasks.list(msg('x'))[0]?.state === 'succeeded');
  f.engine.accept(msg('new', '/new', 'topic-a')); f.engine.accept(msg('c', '任务', 'topic-a'));
  await wait(() => threads.length === 3 && f.tasks.list(msg('x'))[0]?.state === 'succeeded');
  await wait(() => f.store.get('c')?.state === 'replied');
  f.engine.accept(msg('select', `/session ${first.workstreamId}`, 'topic-a')); f.engine.accept(msg('d', '继续', 'topic-a'));
  await wait(() => threads.length === 4); assert.deepEqual(threads, [undefined, undefined, undefined, 'thread-1']);
});

test('restart marks in-flight revisions unknown and executions interrupted without replay', async t => {
  const f = setup(t); f.engine.accept(msg('first')); const task = f.tasks.list(msg('x'))[0]; f.tasks.start(task);
  const m = msg('change', '追加'); f.store.enqueue(m); f.tasks.amend(task, m); f.tasks.dispatch('change', 'submitting');
  f.engine.start(); await new Promise(resolve => setTimeout(resolve, 50));
  assert.equal(f.tasks.get(task.id)?.state, 'interrupted'); assert.equal(f.tasks.revisions(task.id, 'unknown').length, 1);
  assert.equal(f.prompts.length, 0);
});

test('routing failure rolls back acceptance, task and all progress outputs together', t => {
  const f = setup(t);
  f.store.db.exec("CREATE TRIGGER fail_output BEFORE INSERT ON outbox BEGIN SELECT RAISE(ABORT,'disk_error'); END");
  assert.throws(() => f.engine.accept(msg('first')), /disk_error/);
  assert.equal(f.store.get('first'), undefined); assert.equal(f.tasks.list(msg('x')).length, 0);
});

test('oversized assembled input leaves materials intact and no partial task or workstream', t => {
  const f = setup(t);
  for (let n = 0; n < 6; n++) f.engine.accept(msg(`m-${n}`, '/material ' + '材料'.repeat(7000)));
  f.engine.accept(msg('run', '/run 开始'));
  assert.equal(f.tasks.list(msg('x')).length, 0); assert.equal(f.tasks.streams(msg('x')).length, 0);
  assert.equal(f.store.get('m-0')?.state, 'material'); assert.equal(f.store.get('run')?.state, 'awaiting_reply');
});

test('a revision between claim and runtime readiness is sent exactly once, outside the frozen prompt', async t => {
  const inputs: string[] = []; const steers: string[] = [];
  const f = setup(t, { async run(r) { inputs.push(r.prompt); r.onReady?.({ async steer(text) { steers.push(text); return 'accepted'; } }); return result; } });
  f.engine.start(); f.engine.accept(msg('first'));
  const task = f.tasks.list(msg('x'))[0]; f.engine.accept(msg('early', `/amend ${task.id} UNIQUE_REVISION`));
  await wait(() => f.tasks.get(task.id)?.state === 'succeeded');
  assert.equal(inputs.length, 1); assert.equal(steers.length, 1); assert.doesNotMatch(inputs[0], /UNIQUE_REVISION/); assert.match(steers[0], /UNIQUE_REVISION/);
});

test('legacy cwd is not adopted as a scratch directory for new tasks', async t => {
  const requests: RunRequest[] = []; const f = setup(t, { async run(r) { requests.push(r); return result; } }, true);
   f.store.bindWorkspace('chat', join(f.dir, 'two')); f.store.saveThread('chat', 'old-session');
  f.engine.start(); f.engine.accept(msg('first')); await wait(() => requests.length === 1);
  assert.notEqual(requests[0].cwd, join(f.dir, 'two')); assert.equal(requests[0].threadId, undefined);
});

test('a cancellation with failed durable acceptance does not interrupt the execution', async t => {
  let started = false; let aborted = false;
  const f = setup(t, { run(r) { started = true; return new Promise((_resolve, reject) => r.signal.addEventListener('abort', () => { aborted = true; reject(new RuntimeError('cancelled')); }, { once: true })); } });
  f.engine.start(); f.engine.accept(msg('first')); await wait(() => started);
  f.store.db.exec("CREATE TRIGGER fail_cancel BEFORE INSERT ON outbox WHEN NEW.inboxKey='stop' BEGIN SELECT RAISE(ABORT,'disk_error'); END");
  assert.throws(() => f.engine.accept(msg('stop', '/cancel')), /disk_error/);
  assert.equal(aborted, false); assert.equal(f.store.get('first')?.cancelRequested, 0);
  f.store.db.exec('DROP TRIGGER fail_cancel'); f.engine.accept(msg('stop', '/cancel')); await wait(() => aborted);
});

test('maintenance prevents claiming tasks and durable local cancellation is observed without a new Feishu message',async t=>{
 let starts=0;const f=setup(t,{run(r){starts++;return new Promise((_resolve,reject)=>r.signal.addEventListener('abort',()=>reject(new RuntimeError('cancelled')),{once:true}));}});
 f.engine.start();f.store.db.prepare("INSERT INTO settings VALUES('maintenance','test')").run();f.engine.accept(msg('held'));
 await new Promise(r=>setTimeout(r,80));assert.equal(starts,0);assert.equal(f.tasks.get(f.store.get('held')!.taskId!)?.state,'queued');
 f.store.db.prepare("DELETE FROM settings WHERE key='maintenance'").run();await wait(()=>starts===1);
 const task=f.tasks.get(f.store.get('held')!.taskId!)!;f.tasks.cancel(task);await wait(()=>f.tasks.get(task.id)?.state==='cancelled');assert.equal(starts,1);
});

function fixture(t: { after(fn: () => void): void }, materials: MaterialDescriptor[]) {
  const { dir, store } = storeFixture(t, 'namo-task-materials-');
  store.enqueue({ key: 'message', messageId: 'om-message', chatKey: 'app:chat', chatId: 'chat', senderId: 'alice', text: 'task',
    envelope: { version: 1, type: 'text', kind: 'instruction', scopeKey: 'app:chat', materials, limitations: [] } });
  const tasks = new Tasks(store), task = tasks.create(store.get('message')!, { cwd: dir, policyHash: 'policy' });
  return { store, task };
}

const limits = (overrides: Partial<TaskMaterialLimits> = {}): Partial<TaskMaterialLimits> => ({
  maxDescriptors: 8, maxResources: 4, maxTextChars: 64_000, maxResourceBytes: 1_000_000,
  timeoutMs: 1_000, maxSerializedChars: 100_000, ...overrides,
});

function cachedFile(text: string): MaterialExpansion {
  return { source: { appId: 'app', chatId: 'chat', ownerId: 'alice', messageId: 'om-message' }, state: 'parsed',
    nodes: [{ id: 'om-message', depth: 0, type: 'file', state: 'parsed', stages: ['received', 'accessed', 'parsed'],
      untrusted: true, text, bytes: Buffer.byteLength(text) }], limitations: ['cached'], truncated: false };
}

test('cached and newly read files share one resource and byte budget', async t => {
  const descriptors = Array.from({ length: 5 }, (_, index) => ({ type: 'file', resourceKey: `file-${index}`, name: `${index}.txt` }));
  const f = fixture(t, descriptors);
  f.store.db.prepare('INSERT INTO settings(key,value) VALUES(?,?)').run('material:message:0', JSON.stringify(cachedFile('cache')));
  let reads = 0;
  const adapter: MaterialReadAdapter = { async readMessage() { return []; }, async readResource(request) {
    reads++; assert.ok(request.maxBytes <= 20); return { bytes: Buffer.from('data'), fileName: 'read.txt' };
  } };
  const result = await taskMaterials(f.store, f.task, 'app', adapter, value => value,
    limits({ maxResourceBytes: 20 }));
  assert.equal(reads, 3, 'the parsed cache consumes the first of four resource slots');
  assert.equal(result.length, 5);
  assert.equal(result.at(-1)?.nodes[0].error, 'material_resource_count_limit');
  assert.equal(result.at(-1)?.truncated, true);
  assert.equal(result.flatMap(item => item.nodes).reduce((sum, node) => sum + (node.bytes ?? 0), 0), 17);
});

test('empty and failed file reads still consume the shared resource budget', async t => {
  const descriptors = Array.from({ length: 8 }, (_, index) => ({ type: 'file', resourceKey: `empty-${index}`, name: `${index}.txt` }));
  const empty = fixture(t, descriptors);
  let emptyReads = 0;
  const emptyResult = await taskMaterials(empty.store, empty.task, 'app', {
    async readMessage() { return []; }, async readResource() { emptyReads++; return { bytes: Buffer.alloc(0), fileName: 'empty.txt' }; },
  }, value => value, limits());
  assert.equal(emptyReads, 4);
  assert.equal(emptyResult.filter(item => item.nodes.some(node => node.bytes === 0)).length, 4);
  assert.equal(emptyResult.at(-1)?.nodes[0].error, 'material_resource_count_limit');
  assert.equal(emptyResult.at(-1)?.truncated, true);

  const failed = fixture(t, descriptors);
  let failedReads = 0;
  const failedResult = await taskMaterials(failed.store, failed.task, 'app', {
    async readMessage() { return []; }, async readResource() { failedReads++; throw new Error('read failed'); },
  }, value => value, limits());
  assert.equal(failedReads, 4);
  assert.equal(failedResult.at(-1)?.nodes[0].error, 'material_resource_count_limit');


  const binaries = fixture(t, Array.from({ length: 8 }, (_, index) => ({
    type: 'file', resourceKey: `binary-${index}`, name: `${index}.zip`,
  })));
  let binaryReads = 0;
  const binaryResult = await taskMaterials(binaries.store, binaries.task, 'app', {
    async readMessage() { return []; }, async readResource() { binaryReads++; return { bytes: Buffer.from([0, 255]) }; },
  }, value => value, limits());
  assert.equal(binaryReads, 4);
  assert.equal(binaryResult.filter(item => item.nodes[0]?.state === 'accessed').length, 4);
  assert.equal(binaryResult.at(-1)?.nodes[0].error, 'material_resource_count_limit');
});

test('aggregate byte budget is passed to the adapter and stops later reads', async t => {
  const f = fixture(t, Array.from({ length: 4 }, (_, index) => ({ type: 'file', resourceKey: `file-${index}`, name: `${index}.txt` })));
  f.store.db.prepare('INSERT INTO settings(key,value) VALUES(?,?)').run('material:message:0', JSON.stringify(cachedFile('12345')));
  const allowances: number[] = [];
  const adapter: MaterialReadAdapter = { async readMessage() { return []; }, async readResource(request) {
    allowances.push(request.maxBytes);
    return { bytes: Buffer.from('6789'), fileName: 'read.txt' };
  } };
  const result = await taskMaterials(f.store, f.task, 'app', adapter, value => value,
    limits({ maxResourceBytes: 10 }));
  assert.deepEqual(allowances, [5, 1]);
  assert.equal(result.at(-1)?.nodes[0].error, 'resource_size_limit');
  assert.equal(result.at(-1)?.truncated, true);
  assert.ok(result.at(-1)?.limitations.some(value => value.includes('累计字节上限')));
});

test('all nodes from merged forwards share the task text budget', async t => {
  const f = fixture(t, [{ type: 'merge_forward' }, { type: 'merge_forward' }]);
  let calls = 0;
  const adapter: MaterialReadAdapter = { async readResource() { throw new Error('not_used'); }, async readMessage() {
    calls++; return [
      { messageId: 'om-message', chatId: 'chat', type: 'merge_forward' },
      { messageId: `a-${calls}`, parentMessageId: 'om-message', chatId: 'chat', type: 'text', body: JSON.stringify({ text: 'aaa' }) },
      { messageId: `b-${calls}`, parentMessageId: 'om-message', chatId: 'chat', type: 'text', body: JSON.stringify({ text: 'bbbb' }) },
    ];
  } };
  const result = await taskMaterials(f.store, f.task, 'app', adapter, value => value, limits({ maxTextChars: 10 }));
  assert.equal(calls, 2);
  assert.equal(result.flatMap(item => item.nodes).reduce((sum, node) => sum + (node.text?.length ?? 0), 0), 10);
  assert.equal(result[1].truncated, true);
  assert.ok(result[1].limitations.some(value => value.includes('累计文本上限')));
});

test('all resource nodes in one cached forward count toward the shared resource limit', async t => {
  const f = fixture(t, [{ type: 'merge_forward' }]);
  const resourceNodes: MaterialNode[] = Array.from({ length: 3 }, (_, index) => ({ id: `file-${index}`, parentId: 'om-message', depth: 1, type: 'file',
    state: 'parsed', stages: ['received', 'accessed', 'parsed'], untrusted: true, text: `f${index}`, bytes: 2 }));
  const expansion: MaterialExpansion = { source: { appId: 'app', chatId: 'chat', ownerId: 'alice', messageId: 'om-message' }, state: 'parsed',
    nodes: [{ id: 'om-message', depth: 0, type: 'merge_forward', state: 'parsed', stages: ['received', 'accessed', 'parsed'], untrusted: true },
      ...resourceNodes],
    limitations: ['cached future-compatible expansion'], truncated: false };
  f.store.db.prepare('INSERT INTO settings(key,value) VALUES(?,?)').run('material:message:0', JSON.stringify(expansion));
  const adapter: MaterialReadAdapter = { async readMessage() { throw new Error('cache_must_be_used'); }, async readResource() { throw new Error('cache_must_be_used'); } };
  const result = await taskMaterials(f.store, f.task, 'app', adapter, value => value, limits({ maxResources: 2 }));
  assert.equal(result[0].nodes.filter(node => node.bytes).length, 2);
  assert.equal(result[0].nodes.at(-1)?.error, 'material_resource_count_limit');
  assert.equal(result[0].truncated, true);
});

test('descriptor overflow is explicit instead of silently slicing message materials', async t => {
  const f = fixture(t, Array.from({ length: 11 }, (_, index) => ({ type: `unsupported-${index}` })));
  const adapter: MaterialReadAdapter = { async readMessage() { throw new Error('not_used'); }, async readResource() { throw new Error('not_used'); } };
  const result = await taskMaterials(f.store, f.task, 'app', adapter, value => value, limits());
  assert.equal(result.length, 9);
  assert.equal(result.at(-1)?.nodes[0].error, 'material_descriptor_limit');
  assert.equal(result.at(-1)?.truncated, true);
  assert.ok(result.at(-1)?.limitations.some(value => value.includes('其余 3 个未访问')));
});

test('one absolute deadline is shared by every descriptor', async t => {
  const f = fixture(t, [{ type: 'merge_forward' }, { type: 'merge_forward' }, { type: 'merge_forward' }]);
  let calls = 0;
  const adapter: MaterialReadAdapter = { async readResource() { throw new Error('not_used'); }, async readMessage() {
    calls++;
    if (calls === 1) { await new Promise(resolve => setTimeout(resolve, 20)); return [{ messageId: 'om-message', chatId: 'chat', type: 'merge_forward' }]; }
    return await new Promise<never>(() => {});
  } };
  const started = Date.now();
  const result = await taskMaterials(f.store, f.task, 'app', adapter, value => value, limits({ timeoutMs: 40 }));
  assert.ok(Date.now() - started < 150);
  assert.equal(calls, 2);
  assert.ok(result.some(item => item.nodes.some(node => node.error === 'material_timeout' || node.error === 'material_total_timeout')));
  assert.ok(result.some(item => item.truncated && item.limitations.some(value => value.includes('共享读取时限'))));
});

test('serialized prompt allowance rejects a whole material with an explicit marker', async t => {
  const f = fixture(t, [{ type: 'text', text: 'x'.repeat(1_000) }]);
  const adapter: MaterialReadAdapter = { async readMessage() { throw new Error('not_used'); }, async readResource() { throw new Error('not_used'); } };
  const result = await taskMaterials(f.store, f.task, 'app', adapter, value => value, limits({ maxSerializedChars: 600 }));
  assert.equal(result.length, 1);
  assert.equal(result[0].nodes[0].error, 'material_prompt_limit');
  assert.equal(result[0].truncated, true);
  assert.doesNotMatch(JSON.stringify(result), /x{20}/);
  assert.ok(JSON.stringify(result).length <= 600);
});

test('a text preview that exceeds the prompt allowance leaves the original file available', async t => {
  const f = fixture(t, [{ type: 'file', resourceKey: 'file', name: 'CLAUDE.md' }]);
  const bytes = Buffer.from('x'.repeat(1_000));
  const adapter: MaterialReadAdapter = { async readMessage() { throw new Error('not_used'); },
    async readResource() { return { bytes }; } };
  const [material] = await taskMaterials(f.store, f.task, 'app', adapter, value => value,
    limits({ maxSerializedChars: 600 }), undefined, stageTaskFiles(f.task.cwd));
  const [node] = material.nodes;
  assert.equal(node.name, 'CLAUDE.md');
  assert.equal(node.text, undefined);
  assert.match(node.filePath!, /\/attachment-1\.md$/);
  assert.deepEqual(readFileSync(join(f.task.cwd, node.filePath!)), bytes);
});
