import { legacyDatabase } from './helpers.js';
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { Store, type Incoming } from '../src/store.js';
import { Engine } from '../src/engine.js';
import { Schedules } from '../src/schedules.js';
import { waitFor } from './helpers.js';
import { Tasks } from '../src/tasks.js';
import { Recovery } from '../src/recovery.js';
import { loadConfig } from '../src/config.js';

function message(key:string,text:string,senderId='user'):Incoming {return {key,messageId:key,chatKey:'chat',chatId:'chat',senderId,text,envelope:{version:1,type:'text',kind:'instruction',chatType:'p2p',scopeKey:'chat',materials:[],limitations:[]}};}

test('schedules are owned, scoped, durable and missed occurrences are coalesced',t=>{
 const dir=mkdtempSync(join(tmpdir(),'namo-schedule-')),store=new Store(join(dir,'db'));t.after(()=>{store.close();rmSync(dir,{recursive:true,force:true});});
 const m=message('create','/schedule add reminder daily 2030-01-01T09:00+08:00 drink water');store.enqueue(m);
 const schedules=new Schedules(store); const now=Date.parse('2029-12-31T00:00Z');
 const reply=schedules.command(m,()=>({}),now)!;const id=/S-[A-F0-9]{12}/.exec(reply)![0];
 assert.match(schedules.command(message('other',`/schedule delete ${id}`,'other'),()=>({}),now)!,/未找到/);
 const first=Date.parse('2030-01-01T01:00Z'); let count=0;
 schedules.due(first+3*86400000,()=>{count++;}); schedules.due(first+3*86400000,()=>{count++;});assert.equal(count,1);
 assert.equal(store.db.prepare('SELECT nextAt FROM schedules WHERE id=?').get(id)?.nextAt,first+4*86400000);
 assert.match(schedules.command(message('list','/schedule list'),()=>({}),now)!,/2030-01-05T09:00:00\.000\+08:00/);
 assert.match(schedules.command(message('pause',`/schedule pause ${id}`),()=>({}),now)!,/暂停/);
 schedules.due(first+5*86400000,()=>{count++;});assert.equal(count,1);
 assert.match(schedules.command(message('resume',`/schedule resume ${id}`),()=>({}),first+5*86400000)!,/恢复/);
 assert.equal(store.db.prepare('SELECT nextAt FROM schedules WHERE id=?').get(id)?.nextAt,first+6*86400000);
});

test('a quoted pause notice identifies the schedule and explains its outstanding delivery before resuming', t => {
  const dir=mkdtempSync(join(tmpdir(),'namo-schedule-'));
  const store=new Store(join(dir,'db'));
  t.after(()=>{store.close();rmSync(dir,{recursive:true,force:true});});
  const engine=new Engine(store,{async run(){throw Error('unexpected model call');}},
    {async send(){throw Error('unexpected send');}},{dataDir:dir,concurrency:1});
  const source=message('create','/schedule add reminder daily 2099-01-01T09:00+08:00 report');
  engine.accept(source);
  const id=String(store.db.prepare('SELECT id FROM schedules').get()!.id);
  store.db.prepare("UPDATE schedules SET state='paused' WHERE id=?").run(id);
  const occurrence=message(`schedule:${id}:1`,'report');
  store.enqueue(occurrence);
  store.claim(occurrence.key);
  store.finish(occurrence.key,'timeout', 'turn_timeout');
  const delivery=Number(store.db.prepare('SELECT id FROM outbox WHERE inboxKey=?').get(occurrence.key)!.id);
  store.deliveryFailed(delivery,true,'feishu_transport_unknown');
  const alert=message(`schedule-alert:${id}:2`,'');
  store.enqueue(alert);
  store.claim(alert.key);
  store.finish(alert.key,'pause notice');
  const alertOutput=Number(store.db.prepare('SELECT id FROM outbox WHERE inboxKey=?').get(alert.key)!.id);
  store.sending(alertOutput);
  store.sent(alertOutput,'pause-platform-id');
  function quoted(key:string,owner='user') {
    const request=message(key,'恢复',owner);
    request.envelope!.parentId='pause-platform-id';
    engine.accept(request);
    return String(store.db.prepare("SELECT content FROM outbox WHERE inboxKey=? AND kind='result'").get(key)?.content);
  }
  assert.doesNotMatch(quoted('foreign','other'),new RegExp(id+'|D-'+delivery));
  const response=quoted('blocked');
  assert.ok(response.includes(id) && response.includes('/issue D-'+delivery));
  assert.equal(store.db.prepare('SELECT state FROM schedules').get()!.state,'paused');
  assert.equal(store.db.prepare('SELECT state FROM outbox WHERE id=?').get(delivery)!.state,'unknown');
  const recovery=new Recovery(store);
  const actor={id:source.senderId,chatKey:source.chatKey};
  const subject='D-'+delivery;
  const {stamp}=recovery.inspect(subject,actor);
  recovery.resolve({subject,stamp,action:'received',note:'verified in test chat',requestId:'receipt-check'},actor);
  assert.match(quoted('resume'),/已恢复/);
  assert.equal(store.db.prepare('SELECT state FROM schedules').get()!.state,'active');
  assert.match(quoted('repeat'),/已在运行计划中/);
});

test('due reminders and tasks use durable outbox and ordinary task engine',async t=>{
 const dir=mkdtempSync(join(tmpdir(),'namo-schedule-')),store=new Store(join(dir,'db'));let calls=0,prompt='';const sent:string[]=[];
 const engine=new Engine(store,{async run(request){calls++;prompt=request.prompt;return {text:'task done',threadId:'t',turnId:'r'};}},{async send(_c,text,uuid,route){assert.equal(route,undefined);sent.push(text);return uuid;}},{dataDir:dir,concurrency:1,feishu:{allowedUserIds:['user'],allowedChatIds:[],progressUpdates:false,reactions:false}});
 t.after(async()=>{await engine.stop();store.close();rmSync(dir,{recursive:true,force:true});});
 for(const [key,kind] of [['a','reminder'],['b','task']]){
  const m=message(key,`/schedule add ${kind} once 2030-01-01T09:00+08:00 hello ${kind}`);store.enqueue(m);assert.match(new Schedules(store).command(m,()=>({}),Date.parse('2029-01-01'))!,/已创建/);
 }
 // Bind the task to the actual project policy selected by the engine.
 const source=store.get('b')!;const bound=(engine as unknown as {workspace(m:Incoming):unknown}).workspace(source);
 store.db.prepare("UPDATE schedules SET binding=?,nextAt=? WHERE kind='task'").run(JSON.stringify(bound),Date.now()-1);
 store.db.prepare("UPDATE schedules SET nextAt=? WHERE kind='reminder'").run(Date.now()-1);
 store.db.prepare("UPDATE inbox SET state='replied' WHERE key IN ('a','b')").run();
 engine.start();await waitFor(()=>sent.includes('task done')&&sent.some(x=>x.includes('定时提醒')),5000);
 assert.equal(calls,1);assert.match(prompt,/No person is present/);assert.equal(store.db.prepare("SELECT COUNT(*) n FROM schedules WHERE state='completed'").get()?.n,2);
});

test('schedule tasks keep their own workstream and do not consume a user conversation or materials',t=>{
 const dir=mkdtempSync(join(tmpdir(),'namo-schedule-')),store=new Store(join(dir,'db'));t.after(()=>{store.close();rmSync(dir,{recursive:true,force:true});});
 const source=message('create','/schedule add task daily 2030-01-01T09:00+08:00 scheduled');store.enqueue(source);
 const reply=new Schedules(store).command(source,()=>({}),Date.parse('2029-01-01'))!,id=/S-[A-F0-9]{12}/.exec(reply)![0];
 const tasks=new Tasks(store),project={cwd:dir,policyHash:'test'},user=message('user','ordinary');store.enqueue(user);
 const ordinary=tasks.create(store.get('user')!,project);
 const material=message('material','staged');store.enqueue(material);tasks.material(store.get('material')!,project);
 const run=(at:number)=>{const key=`schedule:${id}:${at}`,m=message(key,'scheduled');store.enqueue(m);return tasks.create(store.get(key)!,project);};
 const first=run(1),second=run(2);
 assert.notEqual(first.workstreamId,ordinary.workstreamId);assert.equal(first.workstreamId,second.workstreamId);
 assert.equal(tasks.binding(store.get('user')!)?.id,ordinary.workstreamId);
 assert.equal(store.get('material')?.state,'material');
 assert.doesNotMatch(tasks.prompt(first),/staged/);
});

test('version 13 upgrades in place and keeps existing rows', async t=>{
 const dir=mkdtempSync(join(tmpdir(),'namo-schedule-migrate-')),path=join(dir,'db');t.after(()=>rmSync(dir,{recursive:true,force:true}));
 const old=await legacyDatabase(path,13);old.exec("INSERT INTO inbox(key,messageId,chatKey,chatId,senderId,text,createdAt) VALUES('kept','kept','c','c','u','hello',1)");old.close();
 const upgraded=new Store(path);assert.equal(upgraded.get('kept')?.text,'hello');assert.equal(upgraded.db.prepare('PRAGMA user_version').get()?.user_version,16);
 assert.deepEqual(upgraded.db.prepare('PRAGMA foreign_key_check').all(),[]);upgraded.close();
});

test('rejects invalid calendar dates and untrusted group commands',t=>{
 const dir=mkdtempSync(join(tmpdir(),'namo-schedule-')),store=new Store(join(dir,'db'));t.after(()=>{store.close();rmSync(dir,{recursive:true,force:true});});
 const m=message('invalid','/schedule add reminder once 2030-02-30T09:00+08:00 hello');
 assert.match(new Schedules(store).command(m,()=>({}),Date.parse('2029-01-01'))!,/无效/);
 m.envelope!.chatType='group';assert.match(new Schedules(store).command(m,()=>({}))!,/私聊/);
});

test('accepts a direct rich-text command but rejects attached content',t=>{
 const dir=mkdtempSync(join(tmpdir(),'namo-schedule-')),store=new Store(join(dir,'db'));t.after(()=>{store.close();rmSync(dir,{recursive:true,force:true});});
 const m=message('post','/schedule add reminder once 2030-01-01T09:00+08:00 hello');m.envelope!.type='post';store.enqueue(m);
 assert.match(new Schedules(store).command(m,()=>({}),Date.parse('2029-01-01'))!,/已创建/);
 const attached=message('attached',m.text);attached.envelope!.type='post';attached.envelope!.materials=[{type:'image'}];
 assert.match(new Schedules(store).command(attached,()=>({}),Date.parse('2029-01-01'))!,/不带附件/);
 const quoted=message('quoted','/schedule list');quoted.envelope!.parentId='earlier-card';
 assert.match(new Schedules(store).command(quoted,()=>({}))!,/S-[A-F0-9]{12}/);
});

test('trigger and schedule cursor roll back together on persistence failure',t=>{
 const dir=mkdtempSync(join(tmpdir(),'namo-schedule-')),store=new Store(join(dir,'db'));t.after(()=>{store.close();rmSync(dir,{recursive:true,force:true});});
 const m=message('origin','/schedule add reminder daily 2030-01-01T09:00+08:00 hello');store.enqueue(m);
 const s=new Schedules(store);s.command(m,()=>({}),Date.parse('2029-01-01'));
 const due=Date.parse('2030-01-01T01:00Z');
 assert.throws(()=>s.due(due,()=>{store.enqueue(message('synthetic','hello'));throw new Error('storage failed');}),/storage failed/);
 assert.equal(store.get('synthetic'),undefined);assert.equal(store.db.prepare('SELECT nextAt FROM schedules').get()?.nextAt,due);
 let calls=0;s.due(due,()=>{calls++;});assert.equal(calls,1);
});

test('deferred dispatch retains the occurrence until it can be accepted',t=>{
 const dir=mkdtempSync(join(tmpdir(),'namo-schedule-')),store=new Store(join(dir,'db'));t.after(()=>{store.close();rmSync(dir,{recursive:true,force:true});});
 const source=message('origin','/schedule add reminder once 2030-01-01T09:00+08:00 hello');store.enqueue(source);
 const schedules=new Schedules(store);schedules.command(source,()=>({}),Date.parse('2029-01-01'));
 const due=Date.parse('2030-01-01T01:00Z');schedules.due(due,()=>false);
 assert.equal(store.db.prepare('SELECT state FROM schedules').get()?.state,'active');
 assert.equal(store.db.prepare('SELECT nextAt FROM schedules').get()?.nextAt,due);
 let count=0;schedules.due(due,()=>{count++;});assert.equal(count,1);
 assert.equal(store.db.prepare('SELECT state FROM schedules').get()?.state,'completed');
});

test('revoked user cannot trigger a saved reminder after restart',async t=>{
 const dir=mkdtempSync(join(tmpdir(),'namo-schedule-')),store=new Store(join(dir,'db'));const source=message('origin','/schedule add reminder daily 2030-01-01T09:00+08:00 hello');store.enqueue(source);
 new Schedules(store).command(source,()=>({}),Date.parse('2029-01-01'));store.db.prepare("UPDATE schedules SET nextAt=?").run(Date.now()-1);store.db.prepare("UPDATE inbox SET state='replied'").run();
 let sent=0;const engine=new Engine(store,{async run(){throw new Error('unexpected');}},{async send(){sent++;return 'id';}},{dataDir:dir,concurrency:1,feishu:{allowedUserIds:[],allowedChatIds:[]}});
 t.after(async()=>{await engine.stop();store.close();rmSync(dir,{recursive:true,force:true});});engine.start();
 await waitFor(()=>store.db.prepare('SELECT state FROM schedules').get()?.state==='paused',3000);assert.equal(sent,0);
});

test('scheduled work adopts current directories after the obsolete named binding is removed',async t=>{
 const dir=mkdtempSync(join(tmpdir(),'namo-schedule-')),store=new Store(join(dir,'db'));let cwd='';
 const source=message('origin','/schedule add task once 2030-01-01T09:00+08:00 work');store.enqueue(source);
 const reply=new Schedules(store).command(source,()=>({cwd:'/obsolete',policyHash:'old'}),Date.parse('2029-01-01'))!,id=/S-[A-F0-9]{12}/.exec(reply)![0];
 store.db.prepare('UPDATE schedules SET nextAt=? WHERE id=?').run(Date.now()-1,id);store.db.prepare("UPDATE inbox SET state='replied' WHERE key='origin'").run();
 const engine=new Engine(store,{async run(r){cwd=r.cwd;return {text:'done',threadId:'thread',turnId:'turn'};}},{async send(_chat,_text,uuid){return uuid;}},{dataDir:dir,concurrency:1,feishu:{allowedUserIds:['user'],allowedChatIds:[],progressUpdates:false,reactions:false}});
 t.after(async()=>{await engine.stop();store.close();rmSync(dir,{recursive:true,force:true});});engine.start();
 await waitFor(()=>store.db.prepare("SELECT state FROM tasks").get()?.state==='succeeded',3000);
 assert.notEqual(cwd,'/obsolete');assert.match(cwd,/workspaces/);
 assert.equal(store.db.prepare('SELECT state FROM schedules WHERE id=?').get(id)?.state,'completed');
});

test('overlapping schedule triggers are counted for the owner',async t=>{
 const dir=mkdtempSync(join(tmpdir(),'namo-schedule-')),store=new Store(join(dir,'db'));
 const source=message('origin','/schedule add reminder daily 2030-01-01T09:00+08:00 hello');store.enqueue(source);
 const reply=new Schedules(store).command(source,()=>({}),Date.parse('2029-01-01'))!,id=/S-[A-F0-9]{12}/.exec(reply)![0];
 store.db.prepare('UPDATE schedules SET nextAt=? WHERE id=?').run(Date.now()-1,id);store.db.prepare("UPDATE inbox SET state='replied' WHERE key='origin'").run();
 const key=`schedule:${id}:1`;store.enqueue(message(key,'pending'));store.db.prepare("UPDATE inbox SET state='waiting' WHERE key=?").run(key);
 const engine=new Engine(store,{async run(){throw Error('unexpected');}},{async send(_c,_t,uuid){return uuid;}},{dataDir:dir,concurrency:1,feishu:{allowedUserIds:['user'],allowedChatIds:[],progressUpdates:false,reactions:false}});
 t.after(async()=>{await engine.stop();store.close();rmSync(dir,{recursive:true,force:true});});engine.start();
 await waitFor(()=>!!store.db.prepare('SELECT 1 FROM settings WHERE key=?').get(`schedule-status:${id}`),3000);
 assert.match(new Schedules(store).command(message('list','/schedule list'),()=>({}))!,/跳过 1 次触发/);
});

test('an unrelated saved authorization change does not pause an authorized scheduled task',async t=>{
 const dir=mkdtempSync(join(tmpdir(),'namo-schedule-')),file=join(dir,'config.json');
 const raw={dataDir:dir,feishu:{appId:'app',appSecret:'fixture',allowedUserIds:['user']},codex:{}};writeFileSync(file,JSON.stringify(raw));
 const config=loadConfig(file),store=new Store(join(dir,'db'));let calls=0;
 const engine=new Engine(store,{async run(){calls++;return {text:'done',threadId:'t',turnId:'r'};}},{async send(_c,_t,id){return id;}},config);
 t.after(async()=>{await engine.stop();store.close();rmSync(dir,{recursive:true,force:true});});
 const source=message('create','/schedule add task once 2030-01-01T09:00+08:00 work');store.enqueue(source);
 const project=(engine as unknown as {workspace(m:Incoming):unknown}).workspace(source);
 new Schedules(store).command(source,()=>project,Date.parse('2029-01-01'));
 store.db.prepare('UPDATE schedules SET nextAt=?').run(Date.now()-1);store.db.prepare("UPDATE inbox SET state='replied' WHERE key='create'").run();
 raw.feishu.allowedUserIds.push('other');writeFileSync(file,JSON.stringify(raw));engine.start();
 await waitFor(()=>calls===1,4000);assert.equal(store.db.prepare('SELECT state FROM schedules').get()?.state,'completed');
});

test('natural language schedule tool persists, scopes and deduplicates operations', t=>{
 const dir=mkdtempSync(join(tmpdir(),'namo-schedule-tool-')),store=new Store(join(dir,'db'));t.after(()=>{store.close();rmSync(dir,{recursive:true,force:true});});
 const m=message('natural','每天搜索并更新项目');store.enqueue(m);
 const schedules=new Schedules(store),args={operation:'create',kind:'task',frequency:'daily',time:'2099-01-01T09:00+08:00',content:'搜索并更新项目，有新增时简报'};
 const first=schedules.tool(m,args,'call-1',()=>({cwd:dir,policyHash:'policy'})) as {result:string};
 assert.match(first.result,/已创建/);assert.match((schedules.tool(m,args,'call-1',()=>({})) as {result:string}).result,/已创建/);
 assert.equal(store.db.prepare('SELECT COUNT(*) n FROM schedules').get()?.n,1);
 assert.match((schedules.tool(m,{operation:'list'},'call-2',()=>({})) as {result:string}).result,/2099-01-01T09:00:00.000\+08:00/);
 const id=/S-[A-F0-9]{12}/.exec(first.result)![0];
 const other=message('other','删除任务','other');store.enqueue(other);
 assert.match((schedules.tool(other,{operation:'delete',id},'call-3',()=>({})) as {result:string}).result,/未找到/);
 assert.match((schedules.tool({...m,key:'schedule:S-AAAAAAAAAAAA:1'},args,'call-4',()=>({})) as {error:string}).error,/不能自行/);
 assert.equal(store.db.prepare('SELECT state FROM schedules').get()?.state,'active');
 assert.match((schedules.tool(m,{operation:'pause',id},'call-5',()=>({})) as {result:string}).result,/已暂停/);
});
