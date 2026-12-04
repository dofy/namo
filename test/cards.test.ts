import { test } from 'node:test';
import assert from 'node:assert/strict';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { Store } from '../src/store.js';
import { Tasks } from '../src/tasks.js';
import { Cards, renderCompletedProgressCard, renderTaskCard, structuredResult, taskTitleSummary } from '../src/cards.js';
import { Feedback } from '../src/feedback.js';
import { makeRedactor } from '../src/safety.js';
import { Engine, SendError } from '../src/engine.js';
import { recordProgress, progressTotals, readProgress, type PublicProgressEvent } from '../src/public-progress.js';
import { progressState, recordActivity } from '../src/feedback.js';

const input={key:'first',messageId:'first',senderId:'alice',chatKey:'chat',chatId:'chat',text:'request'};
function setup(t:any){const dir=mkdtempSync(join(tmpdir(),'namo-cards-')),s=new Store(join(dir,'bot.sqlite'));t.after(()=>{s.close();rmSync(dir,{recursive:true,force:true});});s.enqueue(input);const tasks=new Tasks(s),task=tasks.create(s.get('first')!,{cwd:'/tmp',policyHash:'policy'});s.addOutput('first','progress','<script>alert(1)</script> @all');const out=s.nextOutput()!,cards=new Cards(s);cards.prepare(out);s.sending(out.id);s.sent(out.id,'platform');const tokens=s.db.prepare('SELECT action,token FROM card_actions').all();const event=(action:string)=>({operator:{open_id:'alice'},context:{open_chat_id:'chat',open_message_id:'platform'},action:{value:{namo:String(tokens.find(x=>x.action===action)!.token)}}});return {s,tasks,task,cards,out,event};}
test('progress cards expose one text action bound to the owner and delivered message',t=>{
  const f=setup(t), payload=String(f.s.db.prepare('SELECT payload FROM outbox').get()?.payload);
  assert.match(payload,/排队中/);assert.doesNotMatch(payload,/<script>|@all|停止任务/);
  assert.deepEqual(f.s.db.prepare('SELECT action FROM card_actions').all().map(row=>row.action),['details']);
  const column=JSON.parse(payload).body.elements.at(-1).columns[0];
  const [button]=column.elements;
  assert.equal(column.width,'auto');assert.equal(button.type,'primary_text');assert.equal(button.size,'tiny');
  const event={...f.event('details'),action:{value:button.behaviors[0].value}};
  assert.equal(f.cards.accept({...event,operator:{open_id:'bob'}}).toast.type,'error');
  assert.equal(f.cards.accept({...event,context:{...event.context,open_message_id:'wrong'}}).toast.type,'error');
  assert.equal(f.cards.accept(event).toast.type,'info');
  assert.equal(f.tasks.get(f.task.id)?.state,'queued');
  assert.equal(f.s.db.prepare("SELECT COUNT(*) n FROM outbox WHERE kind LIKE 'card-status:%'").get()?.n,1);
});
test('legacy cancel callbacks retain their expiry, version and terminal guards',t=>{
  const f=setup(t),event=f.event('details');
  f.s.db.prepare("UPDATE card_actions SET action='cancel', expiresAt=0").run();
  assert.equal(f.cards.accept(event).toast.type,'error');
  f.s.db.prepare('UPDATE card_actions SET expiresAt=?').run(Date.now()+10000);
  f.s.db.prepare('UPDATE tasks SET inputVersion=2').run();
  assert.equal(f.cards.accept(event).toast.type,'error');
  f.s.db.prepare("UPDATE tasks SET inputVersion=1,state='succeeded'").run();
  assert.equal(f.cards.accept(event).toast.type,'error');assert.equal(f.tasks.get(f.task.id)?.state,'succeeded');
  f.s.db.prepare("UPDATE tasks SET state='queued'").run();
  assert.equal(f.cards.accept(event).toast.type,'info');assert.equal(f.tasks.get(f.task.id)?.state,'cancelled');
  assert.match(f.cards.accept(event).toast.content,/已经处理/);
});
for(const kind of ['validation','unknown','rejected'] as const)test(`card ${kind} failure only falls back when explicitly safe`,async t=>{
 const dir=mkdtempSync(join(tmpdir(),'namo-card-send-')),s=new Store(join(dir,'bot.sqlite'));let calls=0,cards=0,texts=0;const e=new Engine(s,{async run(r){calls++;r.onEvidence?.({id:'check',kind:'command',label:'pnpm test',status:'completed',exitCode:0});return {text:'answer',threadId:'t',turnId:'u'};}},{async send(_c,_text,id){texts++;return id;},async sendCard(){cards++;throw new SendError(kind==='unknown',kind==='validation'?'feishu_230099':kind==='unknown'?'timeout':'feishu_999');}},{dataDir:dir,concurrency:1,feishu:{cards:true}});
 t.after(async()=>{await e.stop();s.close();rmSync(dir,{recursive:true,force:true});});e.start();e.accept(input);const end=Date.now()+5000;while(!['replied','delivery_unknown','delivery_failed'].includes(s.get('first')?.state??'')){if(Date.now()>end)throw Error('timeout');await new Promise(r=>setTimeout(r,10));}assert.equal(calls,1);assert.equal(cards,1);assert.equal(texts,kind==='validation'?1:0);assert.equal(s.get('first')?.state,kind==='validation'?'replied':kind==='unknown'?'delivery_unknown':'delivery_failed');
});

function fixture(t:{after(fn:()=>void):void}) {
  const dir=mkdtempSync(join(tmpdir(),'namo-card-summary-')),store=new Store(join(dir,'db'));
  t.after(()=>{store.close();rmSync(dir,{recursive:true,force:true});});
  store.enqueue({key:'message',messageId:'original',chatId:'chat',chatKey:'chat',senderId:'owner',text:'work'});
  const tasks=new Tasks(store),task=tasks.create(store.get('message')!,{cwd:dir,policyHash:'policy'}),run=tasks.start(task);
  const start=Date.parse('2026-10-27T04:12:51Z');
  store.db.prepare('UPDATE tasks SET startedAt=? WHERE id=?').run(start,task.id);
  const event=(id:string,status:PublicProgressEvent['status'],outcome?:PublicProgressEvent['outcome'])=>
    recordProgress(store,run,{id,kind:'tool',status,text:'命令：'+status,...(outcome?{outcome}:{})});
  return {store,tasks,task,run,start,event};
}

test('task and result card titles show short, sanitized task and result excerpts',t=>{
  const f=fixture(t);f.store.db.prepare('UPDATE inbox SET text=? WHERE key=?').run('整理项目文档并验证 SECRET_VALUE https://example.com/private?token=abc','message');
  const redact=makeRedactor(['SECRET_VALUE']);
  const taskSummary=taskTitleSummary(f.store,f.task,'progress','',redact)!;
  assert.match(taskSummary,/整理项目文档/);assert.doesNotMatch(taskSummary,/SECRET_VALUE|example\.com|token=abc/);assert.ok(Array.from(taskSummary).length<=29);
  f.store.addOutput('message','progress','已收到');const output=f.store.nextOutput()!;
  const card=new Cards(f.store,undefined,undefined,undefined,redact).prepare(output) as any;
  assert.match(card.body.elements[0].columns[0].elements[0].content,/整理项目文档/);
  f.store.db.prepare("UPDATE tasks SET state='succeeded' WHERE id=?").run(f.task.id);
  const task=f.tasks.get(f.task.id)!;const content='**已完成**\n**更新文档和测试**\n\n> [!NOTE] 额外信息';
  f.store.addOutput('message','result',content);const result=f.store.db.prepare("SELECT * FROM outbox WHERE kind='result'").get() as any;
  const final=new Cards(f.store).prepare(result) as any;assert.equal(final.header.title.content,'✅ 已完成 · 更新文档和测试');
  assert.equal(taskTitleSummary(f.store,task,'result','```js\nsecret\n```'),undefined);
  assert.equal(taskTitleSummary(f.store,task,'result','> [!NOTE] 需要查看详细结果'),'需要查看详细结果');
  assert.equal(taskTitleSummary(f.store,task,'result','已通过 ego_browser 打开页面，网页标题为：**Example Domain**。'),'Example Domain。');
  f.store.db.prepare('UPDATE inbox SET text=? WHERE key=?').run('授权按钮验证：请使用 ego-browser 打开 https://example.com，读取网页标题','message');
  assert.doesNotMatch(taskTitleSummary(f.store,task,'progress','')!,/\[链…/);
});

test('progress card updates preserve the title and avatar and show observed plan steps',async t=>{
  const f=fixture(t);f.store.db.prepare('UPDATE inbox SET text=? WHERE key=?').run('整理并检查文档','message');
  recordActivity(f.store,f.run,'working');f.store.addOutput('message','progress','已收到');
  const out=f.store.nextOutput()!;const initial=new Cards(f.store,undefined,undefined,undefined,undefined,'img_namo').prepare(out) as any;
  assert.equal(initial.config.summary.content,'进行中 · 整理并检查文档');
  f.store.sending(out.id);f.store.sent(out.id,'card');
  const done = {label:'检查文档 SECRET_VALUE <at id="all">',status:'completed'} as const;
  const active = {label:'验证引用',status:'inProgress'} as const;
  const redact = makeRedactor(['SECRET_VALUE']);
  recordProgress(f.store,f.run,{id:'plan',kind:'plan',status:'running',text:'计划',plan:{total:2,completed:1,running:1},steps:[done,active]},redact);
  const completedAt = readProgress(f.store,f.run)!.steps![0].completedAt;
  recordProgress(f.store,f.run,{id:'plan',kind:'plan',status:'completed',text:'计划',plan:{total:2,completed:2,running:0},steps:[done,{...active,status:'completed'}]},redact);
  assert.equal(readProgress(f.store,f.run)!.steps![0].completedAt,completedAt);
  assert.ok(readProgress(f.store,f.run)!.steps!.every(step=>step.completedAt));
  recordProgress(f.store,f.run,{id:'plan',kind:'plan',status:'running',text:'计划',plan:{total:2,completed:1,running:1},steps:[done,active]},redact);
  const patches:any[]=[];const feedback=new Feedback(f.store,{async send(){return 'unused';},async updateCard(_id,card){patches.push(card);}});
  await feedback.tick({cadenceMs:0});
  assert.equal(patches.length,1);
  assert.equal(patches[0].config.summary.content,'进行中 · 整理并检查文档');
  const heading=patches[0].body.elements[0];
  assert.equal(heading.columns[0].elements[0].img_key,'img_namo');
  assert.equal(heading.columns[1].elements[0].content,'**整理并检查文档**');
  const rendered = JSON.stringify(patches[0]);
  assert.match(rendered,/做完 1 \/ 2/);assert.match(rendered,/\*\*验证引用\*\*/);assert.match(rendered,/第 \d+ 分钟/);
  assert.doesNotMatch(rendered,/SECRET_VALUE|<at/);
  f.tasks.finish(f.task,f.run,'完成');
  const result=f.store.db.prepare("SELECT id FROM outbox WHERE kind='result'").get()!;
  f.store.sending(Number(result.id));f.store.sent(Number(result.id),'result');
  await feedback.finalize(f.task.id);
  const panel=patches.at(-1).body.elements.find((element:{tag:string})=>element.tag==='collapsible_panel');
  assert.equal(panel.expanded,false);
  assert.equal(panel.header.title.content,'看过程');
  assert.equal(panel.elements.length,2);
  assert.match(JSON.stringify(panel.elements[0]),/检查文档.*第 \d+ 分钟/);
  assert.match(JSON.stringify(panel.elements[1]),/验证引用/);
  assert.doesNotMatch(JSON.stringify(panel),/查看执行记录|"tag":"button"|SECRET_VALUE/);
});

test('finished cards without a plan show recorded operations inline without exposing arguments',t=>{
  const f=fixture(t);
  f.store.db.prepare('INSERT INTO run_evidence(runId,report) VALUES(?,?)').run(f.run,JSON.stringify({
    runId:f.run,state:'collecting',git:{status:'unavailable'},items:[
      {id:'check',kind:'command',label:'git status --repo /private/project',status:'completed',exitCode:0},
      {id:'file',kind:'files',label:'file',status:'running',files:[{path:'PRIVATE_FILE'}]},
      {id:'test',kind:'command',label:'pnpm test',status:'completed',exitCode:1},
    ],
  }));
  f.tasks.finish(f.task,f.run,'完成');
  const task=f.tasks.get(f.task.id)!;
  const card=renderCompletedProgressCard(task,progressState(f.store,task),undefined,undefined,undefined,'token');
  const panel=card.body.elements.at(-1) as {tag:string; elements:{text:{content:string}}[]};
  assert.equal(panel.tag,'collapsible_panel');
  assert.deepEqual(panel.elements.map(e=>e.text.content),
    ['git status · 已结束','修改文件 · 结果未知','pnpm test · 失败']);
  assert.doesNotMatch(JSON.stringify(panel),/PRIVATE_FILE|private\/project|查看执行记录|"tag":"button"/);
});

test('task card titles use distinct status emoji',t=>{
  const f=fixture(t);
  for(const [state,expected] of [['queued','⏳ 排队中'],['waiting','💬 等待你补充'],['failed','⚠️ 未完成'],['cancelled','⏹️ 已停止']] as const){
    const card=renderTaskCard({...f.task,state},'content','result',0) as any;assert.equal(card.header.title.content,expected);
  }
});

test('progress uses explicit local time and literal public text within a Markdown layout',t=>{
  const f=fixture(t);recordActivity(f.store,f.run,'working');
  recordProgress(f.store,f.run,{id:'comment',kind:'commentary',status:'completed',text:'已检查 **unsafe** [link](javascript:bad) <at user_id="all">hello</at>'});
  const state=progressState(f.store,f.tasks.get(f.task.id)!,f.start+52_000,'Asia/Shanghai');
  assert.match(state.content,/2026-10-27 12:12:51/);assert.match(state.content,/Asia\/Shanghai/);
  assert.doesNotMatch(state.content,/04:12:51|UTC|<at/);assert.match(state.content,/52 秒/);
  assert.ok(state.content.includes('\\*\\*unsafe\\*\\*'));
  const card=renderTaskCard(f.tasks.get(f.task.id)!,state.content,'progress',0,[],state.totals) as any;
  assert.equal(card.elements[0].tag,'markdown');assert.match(card.elements[0].content,/\*\*最近进展\*\*/);
  const newYork=progressState(f.store,f.tasks.get(f.task.id)!,f.start+52_000,'America/New_York');
  assert.match(newYork.content,/2026-10-27 00:12:51/);
});

test('terminal summary removes progress and counts tools across runs, not claims in commentary',t=>{
  const f=fixture(t);
  recordProgress(f.store,f.run,{id:'plan',kind:'plan',status:'running',text:'计划：1/2',plan:{total:2,completed:1,running:1}});
  f.event('a','running');f.event('a','completed','success');f.event('a','completed','success');
  f.event('b','failed','failure');f.event('c','completed','unknown');f.event('d','running');
  for(let i=0;i<6;i++)recordProgress(f.store,f.run,{id:'comment'+i,kind:'commentary',status:'completed',text:'私人进展：86项测试全部成功'});
  assert.ok(!readProgress(f.store,f.run)!.events.some(e=>e.kind==='plan'));
  f.store.db.prepare("UPDATE task_runs SET state='waiting' WHERE id=?").run(f.run);
  f.store.db.prepare("INSERT INTO task_runs(id,taskId,inputVersion,state,startedAt) VALUES('resumed',?,2,'running',?)").run(f.task.id,f.start+60_000);
  recordProgress(f.store,'resumed',{id:'a',kind:'tool',status:'completed',text:'第二轮命令结束',outcome:'success'});
  assert.deepEqual(progressTotals(f.store,f.task.id),{total:5,succeeded:2,failed:1,unknown:2,plan:{total:2,completed:1,running:1},limited:false});
  f.store.db.prepare("UPDATE tasks SET state='succeeded',finishedAt=? WHERE id=?").run(f.start+100_000,f.task.id);
  const state=progressState(f.store,f.tasks.get(f.task.id)!,f.start+200_000,'Asia/Shanghai');
  assert.match(state.content,/总用时：1 分 40 秒/);assert.match(state.content,/1 \/ 2 已完成/);
  assert.match(state.content,/成功 2 · ❌ 失败 1 · ⚪ 未确认 2/);
  assert.doesNotMatch(state.content,/最近进展|最近活动|状态核对|私人进展|86项/);
  const card=renderTaskCard(f.tasks.get(f.task.id)!,state.content,'progress',0,[],state.totals) as any;
  assert.equal(card.header,undefined);assert.equal(card.elements[0].tag,'note');
  assert.match(JSON.stringify(card),/处理结束 · 用时：1 分 40 秒 · 工具调用 5 次 · 失败 1 次 · 未确认 2 次/);
  assert.doesNotMatch(JSON.stringify(card),/已完成|执行统计|成功 2|开始时间|停止任务/);
  const result=renderTaskCard(f.tasks.get(f.task.id)!,'actual result','result',0) as any;
  assert.equal(result.header.title.content,'✅ 已完成');assert.match(JSON.stringify(result),/actual result/);
});

test('bounded and legacy projections label incomplete statistics explicitly',t=>{
  const f=fixture(t);
  for(let i=0;i<270;i++)f.event('tool'+i,'completed','success');
  assert.equal(progressTotals(f.store,f.task.id).total,256);assert.equal(progressTotals(f.store,f.task.id).limited,true);
  f.store.db.prepare("UPDATE tasks SET state='failed',finishedAt=? WHERE id=?").run(f.start+120_000,f.task.id);
  const state=progressState(f.store,f.tasks.get(f.task.id)!);
  assert.match(state.content,/记录有限|不能视为完整总量/);assert.match(state.content,/未提供结构化计划/);
  assert.doesNotMatch(state.content,/最近进展/);
  const card=renderTaskCard(f.tasks.get(f.task.id)!,state.content,'progress',0,[],state.totals);
  assert.match(JSON.stringify(card),/工具调用 256 次（记录有限）/);
  assert.doesNotMatch(JSON.stringify(card),/失败 0|未确认 0/);
  const report=readProgress(f.store,f.run)!;
  delete report.limited;for(const entry of report.seen){delete entry.kind;delete entry.outcome;}
  f.store.db.prepare('UPDATE run_progress SET report=? WHERE runId=?').run(JSON.stringify(report),f.run);
  assert.equal(progressTotals(f.store,f.task.id).limited,true);assert.equal(progressTotals(f.store,f.task.id).succeeded,0);
});

test('active and ended duplicates compact visually without losing factual tool counts',t=>{
  const f=fixture(t);f.event('first','completed','success');f.event('second','completed','success');
  const state=progressState(f.store,f.tasks.get(f.task.id)!);
  assert.match(state.content,/✅.*× 2/);assert.equal(progressTotals(f.store,f.task.id).total,2);
  for(const terminal of ['cancelled','interrupted']){
    f.store.db.prepare('UPDATE tasks SET state=?,finishedAt=? WHERE id=?').run(terminal,f.start+3601_000,f.task.id);
    const ended=progressState(f.store,f.tasks.get(f.task.id)!);
    assert.match(ended.content,/1 小时 0 分 1 秒/);assert.doesNotMatch(ended.content,/最近进展/);
    const card=renderTaskCard(f.tasks.get(f.task.id)!,ended.content,'progress',0) as any;
    assert.equal(card.header,undefined);assert.doesNotMatch(JSON.stringify(card),/处理结束|已完成|执行统计/);
    assert.match(JSON.stringify(card),terminal==='cancelled'?/已停止/:/执行中断/);
  }
});

test('malformed plan metadata cannot produce invented step counts',t=>{
  const f=fixture(t);
  for(const plan of [[],{total:3,completed:1},{total:1,completed:2,running:0},{total:2,completed:1,running:0,extra:9}]){
    recordProgress(f.store,f.run,{id:'bad-plan',kind:'plan',status:'completed',text:'malformed plan',plan} as PublicProgressEvent);
  }
  assert.equal(readProgress(f.store,f.run),undefined);
});

test('result footer uses the recorded top-level turn and frozen task model, never the directory', t => {
  const f=fixture(t);
  f.tasks.saveRun(f.run, 'root-thread', 'root-turn');
  f.store.db.prepare('INSERT INTO settings(key,value) VALUES(?,?)').run(`task-model:${f.task.id}`, JSON.stringify('gpt-example'));
  f.store.db.prepare('INSERT INTO run_evidence(runId,report) VALUES(?,?)').run(f.run, JSON.stringify({
    version:1, runId:f.run, state:'finished', truncated:false,
    items:[{id:'tool',kind:'tool',label:'tool',status:'completed'}], git:{before:null,after:null,status:'unavailable'},
  }));
  f.tasks.finish(f.task,f.run,'A result');
  const output=f.store.db.prepare("SELECT * FROM outbox WHERE kind='result' AND part=0").get() as any;
  const cards=new Cards(f.store),card=cards.prepare(output) as any;
  assert.equal(card.body.elements[1].text.content,'主线程 · 任务模型：gpt-example');
  assert.equal(card.body.elements[1].text.tag,'plain_text');
  assert.doesNotMatch(JSON.stringify(card),/目录：|root-thread|root-turn/);
  f.store.db.prepare('UPDATE settings SET value=? WHERE key=?').run(JSON.stringify('later-model'),`task-model:${f.task.id}`);
  const frozen=f.store.db.prepare('SELECT * FROM outbox WHERE id=?').get(output.id) as any;
  assert.deepEqual(cards.prepare(frozen),card, 'a prepared payload must not be recomputed or resent');
});

test('result footer does not invent a source or model for incomplete and legacy execution metadata', t => {
  const f=fixture(t);
  f.store.db.prepare('INSERT INTO run_evidence(runId,report) VALUES(?,?)').run(f.run, JSON.stringify({
    version:1, runId:f.run, state:'finished', truncated:false,
    items:[{id:'tool',kind:'tool',label:'tool',status:'completed'}], git:{before:null,after:null,status:'unavailable'},
  }));
  f.store.db.prepare('INSERT INTO settings(key,value) VALUES(?,?)').run(`task-model:${f.task.id}`, JSON.stringify('unconfirmed-model'));
  f.tasks.finish(f.task,f.run,'Legacy result');
  const output=f.store.db.prepare("SELECT * FROM outbox WHERE kind='result' AND part=0").get() as any;
  const card=new Cards(f.store).prepare(output) as any;
  assert.equal(card.body.elements[1].text.content,'来源未记录 · 模型未确认');
  assert.doesNotMatch(JSON.stringify(card),/主线程|unconfirmed-model|目录：/);
});

test('known thread with unavailable or unsafe model is explicit and progress cards omit directories', t => {
  const f=fixture(t);f.tasks.saveRun(f.run, 'root-thread', 'root-turn');
  f.store.db.prepare('INSERT INTO run_evidence(runId,report) VALUES(?,?)').run(f.run, JSON.stringify({
    version:1, runId:f.run, state:'finished', truncated:false,
    items:[{id:'tool',kind:'tool',label:'tool',status:'completed'}], git:{before:null,after:null,status:'unavailable'},
  }));
  f.store.db.prepare('INSERT INTO settings(key,value) VALUES(?,?)').run(`task-model:${f.task.id}`, JSON.stringify('bad\n<at user_id="all">'));
  const progress=renderTaskCard(f.tasks.get(f.task.id)!,'working','progress',0);
  assert.doesNotMatch(JSON.stringify(progress),/目录：/);
  f.tasks.finish(f.task,f.run,'Result');
  const output=f.store.db.prepare("SELECT * FROM outbox WHERE kind='result' AND part=0").get() as any;
  const card=new Cards(f.store).prepare(output) as any;
  assert.equal(card.body.elements[1].text.content,'主线程 · 模型未记录');
  assert.doesNotMatch(JSON.stringify(card),/<at|目录：/);
});

test('continuation and failure cards do not claim a model or thread source', t => {
  const f=fixture(t), task=f.tasks.get(f.task.id)!;
  const continuation=renderTaskCard({...task,state:'succeeded'},'continued','result',1,[],undefined,{source:'main',model:'gpt-example'});
  assert.doesNotMatch(JSON.stringify(continuation),/主线程|任务模型|目录：/);
  f.tasks.finish(task,f.run,'failed','runtime_failed');
  const output=f.store.db.prepare("SELECT * FROM outbox WHERE kind='result' AND part=0").get() as any;
  const card=new Cards(f.store).prepare(output);
  assert.doesNotMatch(JSON.stringify(card),/主线程|任务模型|目录：/);
});


test('structured result escapes untrusted alert content and respects code fences',()=>{
  const elements=structuredResult('Intro\n\n> [!WARNING] risk\n> <at user_id="all">x</at>\n\n---\n\n```text\n---\n> [!NOTE] literal\n```') as any[];
  assert.equal(elements.filter(e=>e.tag==='hr').length,1);
  const box=elements.find(e=>e.tag==='column_set');
  assert.ok(box);assert.equal(box.columns[0].elements[0].margin,'10px 12px 10px 12px');assert.match(JSON.stringify(box),/注意/);assert.doesNotMatch(JSON.stringify(box),/<at/);
  assert.match(JSON.stringify(elements),/literal/);
});

test('result cards fit short answers, prose and wide Markdown content', t => {
  const f = fixture(t);
  const width = (text: string) => (renderTaskCard(f.task, text, 'result', 0) as { config: { width_mode: string } }).config.width_mode;
  assert.equal(width('核对完毕，结果一致。'), 'compact');
  assert.equal(width('这是一段需要正常阅读宽度的普通正文。'.repeat(16)), 'default');
  assert.equal(width('项目 | 状态 | 说明\n--- | :---: | ---\n页面 | 通过 | 已核对'), 'fill');
  assert.equal(width('```text\n项目 | 状态\n--- | ---\n```'), 'default');
  assert.equal(width('```ts\n' + 'x'.repeat(100) + '\n```'), 'fill');
});

test('result tables use native adaptive columns, preserve cell markup and respect code fences', () => {
  const source = [
    '结论：两项需要跟进。',
    '',
    '| 项目 | 结果 | 说明 |',
    '| :--- | ---: | --- |',
    '| 甲 | **57** | 核对 `a\\|b` 与 [报告](https://example.com) |',
    '| 乙 | 74 | <at id=all>所有人</at> |',
    '',
    '## 建议',
    '1. 先核对甲。',
    '',
    '```text',
    '| A | B |',
    '| --- | --- |',
    '| 1 | 2 |',
    '```',
  ].join('\n');
  const blocks = structuredResult(source) as any[];
  assert.deepEqual(blocks.map(block => block.tag), ['markdown', 'table', 'markdown']);
  const table = blocks[1];
  assert.deepEqual(table.header_style, { text_align: 'left', background_style: 'grey', bold: true });
  assert.deepEqual(table.columns.map((column: any) => [column.display_name, column.horizontal_align]),
    [['项目', 'left'], ['结果', 'right'], ['说明', 'left']]);
  const widths = table.columns.map((column: any) => {
    assert.match(column.width, /^\d+%$/);
    return Number.parseInt(column.width, 10);
  }) as number[];
  assert.equal(widths.reduce((total, width) => total + width, 0), 100);
  assert.ok(widths[2] > widths[0] && widths[2] > widths[1]);
  assert.equal(table.row_height, 'auto');
  assert.equal(table.page_size, 2);
  assert.deepEqual(table.rows[0], { c1: '甲', c2: '**57**', c3: '核对 `a|b` 与 [报告](https://example.com)' });
  assert.doesNotMatch(JSON.stringify(table), /<at/);
  assert.match(blocks[2].content, /\*\*建议\*\*[\s\S]*\| A \| B \|/);
});
