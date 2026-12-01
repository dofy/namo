import { migrateAgentModels } from '../src/agent-models.js';
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { mkdtempSync, mkdirSync, readFileSync, writeFileSync, readdirSync, rmSync, chmodSync, existsSync, realpathSync, symlinkSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { delimiter, join } from 'node:path';
import { Store, type Incoming } from '../src/store.js';
import { Management, ManagementError } from '../src/management.js';
import { ClaudeUpdates, fetchLatestClaudeVersion } from '../src/claude-updates.js';
import { startUi } from '../src/ui.js';
import { digest, atomicJson } from '../src/paths.js';
import { Tasks, policyHash } from '../src/tasks.js';
import { request as httpRequest } from 'node:http';
import { once } from 'node:events';
import { connect } from 'node:net';
import { randomBytes } from 'node:crypto';
import { remoteUiOptions } from '../src/remote-ui.js';
import { Profiles } from '../src/profiles.js';
import { execFileSync } from 'node:child_process';
import { initialConfig } from '../src/onboarding.js';
import { loadConfig } from '../src/config.js';
import { Schedules } from '../src/schedules.js';
import { chatWorkspace } from '../src/safety.js';
import { serviceLogs } from '../src/management-operations.js';
import { Back, Home, selectedAction } from '../src/config-prompts.js';

function fixture(t:any,deps:any={}){
 const dir=mkdtempSync(join(tmpdir(),'namo-ui-')),data=join(dir,'data'),project=join(dir,'project'),file=join(dir,'config.json');mkdirSync(data);mkdirSync(project);
 const raw={version:1,agent:'codex',dataDir:data,custom:{keep:'untouched'},feishu:{appId:'cli_test',appSecret:'PRIVATE_TEST_SECRET_7381',allowedUserIds:['alice'],allowedChatIds:[],extraSecret:'PRIVATE_EXTRA_991'},codex:{bin:'codex',home:join(data,'auth'),directories: [project],sandbox:'workspace-write',networkAccess:false,allowLocalCommits:true,denyPaths:[],readPaths:[],timeoutMs:600000},concurrency:1};
 writeFileSync(file,JSON.stringify(raw));const s=new Store(join(data,'bot.sqlite'));s.close();const manager=new Management(file,{status:()=>({running:false,installed:true,registered:false,mode:'stopped'}),diagnose:async()=>[{id:'test',status:'ok',message:'isolated diagnostic'}],...deps});
 t.after(()=>rmSync(dir,{recursive:true,force:true}));return {dir,data,project,file,raw,manager};
}

test('concurrency defaults to eight and legacy values are applied safely without changing the config file',t=>{
 const f=fixture(t);
 assert.equal(f.manager.config().values.concurrency,4);
 assert.equal(JSON.parse(readFileSync(f.file,'utf8')).concurrency,1);
 const raw=JSON.parse(readFileSync(f.file,'utf8'));delete raw.concurrency;
 writeFileSync(f.file,JSON.stringify(raw));const before=readFileSync(f.file,'utf8');
 assert.equal(f.manager.config().values.concurrency,8);
 assert.equal(readFileSync(f.file,'utf8'),before);
});
test('management accepts concurrency 4–64 and rejects invalid changes',t=>{
 const f=fixture(t);
 for(const value of [3,65,4.5])assert.throws(()=>f.manager.save(f.manager.config().revision,{concurrency:value}));
 for(const value of [4,8,64]){f.manager.save(f.manager.config().revision,{concurrency:value});assert.equal(loadConfig(f.file).concurrency,value);}
});

test('model defaults are confirmed only for the matching running configuration', t=>{
 let running=true;
 const f=fixture(t,{status:()=>({running,pid:process.pid})});
 const write=(model:string,agents?:unknown)=>writeFileSync(f.file,JSON.stringify({...f.raw,codex:{...f.raw.codex,model},...(agents?{agents}:{})}));
 const apply=()=>writeFileSync(join(f.data,'health.json'),JSON.stringify({pid:process.pid,configRevision:digest(readFileSync(f.file,'utf8'))}));
 write('service-model');apply();
 assert.deepEqual(f.manager.config().activeModelDefault,{model:'service-model',profile:'codex'});
 write('pending-model');
 assert.equal(f.manager.config().application,'pending');
 assert.equal(f.manager.config().activeModelDefault,undefined);
 apply();assert.equal(f.manager.config().activeModelDefault.model,'pending-model');
 write('');apply();assert.deepEqual(f.manager.config().activeModelDefault,{model:'',profile:'codex'});
 write('base-model',{defaultProfile:'special',profiles:{special:{adapter:'codex',model:'profile-model'}}});apply();
 assert.deepEqual(f.manager.config().activeModelDefault,{model:'profile-model',profile:'special'});
 writeFileSync(join(f.data,'health.json'),JSON.stringify({pid:process.pid+1,configRevision:digest(readFileSync(f.file,'utf8'))}));
 assert.equal(f.manager.config().application,'unknown');assert.equal(f.manager.config().activeModelDefault,undefined);
 apply();running=false;assert.equal(f.manager.config().application,'stopped');assert.equal(f.manager.config().activeModelDefault,undefined);
});

test('local GitHub connection probes before saving, binds one paired owner and never accepts browser-supplied executable paths',async t=>{
 const local={executable:'/usr/bin/gh',configDir:'/tmp/gh-fixture',login:'owner',userId:42};let probes=0;
 const f=fixture(t,{localGh:async()=>{probes++;return local;}}),initial=f.manager.config();
 const patch={github:{source:'gh',repositories:[],allowedUserIds:['alice']}};
 assert.throws(()=>f.manager.save(initial.revision,patch),/GitHub 配置无效/);
 await assert.rejects(f.manager.saveGitHub(initial.revision,{github:{...patch.github,allowedUserIds:['alice','bob']}}));assert.equal(probes,0);
 const saved=await f.manager.saveGitHub(initial.revision,patch);assert.equal(saved.github.localGh.login,'owner');
 const raw=JSON.parse(readFileSync(f.file,'utf8'));assert.deepEqual(raw.github,{...patch.github,localGh:local});assert.equal(raw.github.token,undefined);
 assert.equal(raw.custom.keep,'untouched');assert.doesNotMatch(JSON.stringify(saved.github),/executable|configDir/);
 await assert.rejects(f.manager.saveGitHub(initial.revision,patch));assert.equal(probes,1);
 assert.throws(()=>f.manager.save(saved.revision,{github:{...patch.github,localGh:local}}));
 const disabled=f.manager.save(saved.revision,{github:{source:'anonymous',repositories:[],allowedUserIds:[]}});
 assert.equal(disabled.github.credentialConfigured,false);assert.equal(JSON.parse(readFileSync(f.file,'utf8')).github.localGh,undefined);
});

test('failed local GitHub discovery and concurrent edits preserve configuration',async t=>{
 const f=fixture(t,{localGh:async()=>{throw Error('raw secret-bearing child error');}}),before=readFileSync(f.file,'utf8');
 const patch={github:{source:'gh',repositories:[],allowedUserIds:['alice']}};
 await assert.rejects(f.manager.saveGitHub(f.manager.config().revision,patch),e=>{assert.doesNotMatch(String(e),/raw secret/);return true;});
 assert.equal(readFileSync(f.file,'utf8'),before);
 const race=fixture(t,{localGh:async()=>{race.manager.save(race.manager.config().revision,{concurrency:12});return {executable:'/usr/bin/gh',configDir:'/tmp/gh-fixture',login:'owner',userId:42};}});
 await assert.rejects(race.manager.saveGitHub(race.manager.config().revision,patch),/配置已被/);
 assert.equal(race.manager.config().values.concurrency,12);assert.equal(race.manager.config().github.credentialConfigured,false);
});
test('HTTP localizes application errors per request while preserving user task text', async t => {
 const f=fixture(t),ui=await startUi(f.manager);t.after(()=>ui.close());
 const login=await fetch(ui.url+'/api/session',{method:'POST',headers:{Origin:ui.url,'Content-Type':'application/json'},body:JSON.stringify({code:new URL(ui.entryUrl).hash.slice(1)})});
 const cookie=login.headers.get('set-cookie')!;
 const s=new Store(join(f.data,'bot.sqlite'));s.enqueue({key:'locale-task',messageId:'locale-task',chatKey:'chat',chatId:'chat',senderId:'alice',text:'保留我的原文 {0} English'});const task=new Tasks(s).create(s.get('locale-task')!,{cwd:f.project,policyHash:'p'});s.close();
 for(const language of ['en','zh-CN']){
  const headers={Cookie:cookie,'Accept-Language':language};
  const invalid=await fetch(ui.url+'/api/tasks?pageSize=17',{headers});assert.equal(invalid.status,400);
  const error=(await invalid.json()) as {error:string};assert.match(error.error,language==='en'?/Page size/:/每页/);
  const detail=await (await fetch(ui.url+'/api/tasks/'+task.id,{headers})).json() as {title:string};assert.equal(detail.title,'保留我的原文 {0} English');
 }
});
test('configuration projection excludes credentials and preserves unknown fields on save',t=>{const f=fixture(t),before=f.manager.config();assert.doesNotMatch(JSON.stringify(f.manager.state()),/PRIVATE_TEST_SECRET|PRIVATE_EXTRA/);const saved=f.manager.save(before.revision,{concurrency:9});const raw=JSON.parse(readFileSync(f.file,'utf8'));assert.equal(raw.custom.keep,'untouched');assert.equal(raw.feishu.extraSecret,f.raw.feishu.extraSecret);assert.equal(raw.feishu.appSecret,f.raw.feishu.appSecret);assert.equal(saved.values.concurrency,9);assert.equal(readdirSync(join(f.data,'config-backups')).length,1);assert.throws(()=>f.manager.save(before.revision,{concurrency:10}),/配置已被/);});
test('Agent model saves preserve isolated Codex config and reject stale edits',t=>{
 const f=fixture(t),rev=f.manager.config().revision,config=loadConfig(f.file);
 mkdirSync(config.codex.home,{recursive:true});
 const file=join(config.codex.home,'config.toml');
 writeFileSync(file,'# stay\nmodel = "old" # old model\n[features]\nplugins = false\n');
 assert.equal(f.manager.saveExecutionModel(rev,'codex','old','model-one'),'model-one');
 const current=f.manager.config().agentConnections.profiles.find((p:{id:string})=>p.id==='codex');
 assert.equal(current.model,'model-one');
 assert.match(readFileSync(file,'utf8'),/# stay\n# old model\nmodel = "model-one"\n\[features\]\nplugins = false/);
 assert.throws(()=>f.manager.saveExecutionModel(rev,'codex','','model-two'),/修改/);
 assert.throws(()=>f.manager.saveExecutionModel(rev,'unknown','','model-two'));
 assert.throws(()=>f.manager.saveExecutionModel(rev,'codex','model-one','../invalid'));
 assert.equal(f.manager.saveExecutionModel(rev,'codex','model-one',''),'');
 assert.equal(f.manager.config().agentConnections.profiles[0].model,'');
 assert.equal(JSON.parse(readFileSync(f.file,'utf8')).codex.model,undefined);
});
test('legacy Agent model migration seeds native settings once and preserves a native model',t=>{
 const f=fixture(t);
 writeFileSync(f.file,JSON.stringify({...f.raw,codex:{...f.raw.codex,model:'old-codex'},
   agents:{profiles:{claude:{adapter:'claude',enabled:true,model:'old-claude'}}}}));
 const config=loadConfig(f.file), home=join(f.data,'agents','claude','.claude');
 mkdirSync(home,{recursive:true});
 const file=join(home,'settings.json');
 writeFileSync(file,JSON.stringify({model:'native-claude',spinnerTipsEnabled:false}));
 migrateAgentModels(config);
 const stored=f.manager.config();
 const profiles=stored.agentConnections.profiles;
 assert.equal(profiles[0].model,'old-codex');
 assert.equal(profiles[1].model,'native-claude');
 f.manager.saveExecutionModel(stored.revision,'claude','native-claude','');
 f.manager.saveExecutionModel(stored.revision,'codex','old-codex','');
 migrateAgentModels(config);
 assert.deepEqual(JSON.parse(readFileSync(file,'utf8')),{spinnerTipsEnabled:false});
 assert.deepEqual(f.manager.config().agentConnections.profiles.map((p:{model:string})=>p.model),['','']);
});
test('running legacy receiver cannot accept isolated model edits until replaced',t=>{
 const f=fixture(t,{status:()=>({running:true,pid:process.pid})}),rev=f.manager.config().revision;
 assert.equal(f.manager.config().agentModelEditing,false);
 assert.throws(()=>f.manager.saveExecutionModel(rev,'codex','','new-model'),/更新/);
 writeFileSync(join(f.data,'health.json'),JSON.stringify({pid:process.pid,configRevision:rev,isolatedAgentModels:true}));
 assert.equal(f.manager.saveExecutionModel(rev,'codex','','new-model'),'new-model');
});
test('Agent model HTTP endpoint requires the local session and origin',async t=>{
 const f=fixture(t),ui=await startUi(f.manager);t.after(()=>ui.close());
 const revision=f.manager.config().revision, body=JSON.stringify({revision,profile:'codex',expected:'',model:'model-one'});
 const post=(cookie='',origin=ui.url)=>fetch(ui.url+'/api/agent-model',{method:'POST',headers:{'Content-Type':'application/json',Origin:origin,...(cookie?{Cookie:cookie}:{})},body});
 assert.equal((await post()).status,401);
 const login=await fetch(ui.url+'/api/session',{method:'POST',headers:{Origin:ui.url,'Content-Type':'application/json'},body:JSON.stringify({code:new URL(ui.entryUrl).hash.slice(1)})});
 const cookie=login.headers.get('set-cookie')!;
 assert.equal((await post(cookie,'https://attacker.invalid')).status,403);
 assert.equal((await post(cookie)).status,200);
 assert.equal((await post(cookie)).status,409);
});
test('invalid configuration and unapproved fields cannot overwrite saved configuration',t=>{const f=fixture(t),before=readFileSync(f.file,'utf8'),revision=f.manager.config().revision;assert.throws(()=>f.manager.save(revision,{directories:['/missing-namo-directory']}),/校验/);assert.throws(()=>f.manager.save(revision,{dataDir:'/tmp'}),/不允许/);assert.throws(()=>f.manager.save(revision,{sandbox:'danger-full-access'}),/校验/);assert.equal(readFileSync(f.file,'utf8'),before);});
test('UI can open and repair an invalid project path without changing identity or data directory', async t => {
 const f = fixture(t);
 const missing = join(f.dir, 'missing');
 writeFileSync(f.file, JSON.stringify({...f.raw, codex:{...f.raw.codex, directories:[missing], dailyTurnLimit:7}}));
 const ui = await startUi(f.manager);
 t.after(() => ui.close());
 const post = (path: string, body: unknown, cookie = '') => fetch(ui.url + path, {
  method:'POST', headers:{'Content-Type':'application/json', Origin:ui.url, Cookie:cookie}, body:JSON.stringify(body),
 });
 const login = await post('/api/session', {code:new URL(ui.entryUrl).hash.slice(1)});
 assert.equal(login.status, 200);
 const cookie = login.headers.get('set-cookie')!.split(';', 1)[0];
 const before = await fetch(ui.url + '/api/state', {headers:{Cookie:cookie}});
 assert.equal(before.status, 200);
 const state = await before.json();
 assert.equal(state.config.valid, false);
 assert.deepEqual(state.config.values.directories, [missing]);
 assert.equal(state.database.usage, undefined);
 assert.equal((await post('/api/config', {revision:state.config.revision, patch:{directories:[f.project]}}, cookie)).status, 200);
 const after = await fetch(ui.url + '/api/state', {headers:{Cookie:cookie}});
 assert.equal(after.status, 200);
 const repaired = await after.json();
 assert.equal(repaired.config.valid, true);
 assert.equal(repaired.database.usage.limit, 7);
 const saved = JSON.parse(readFileSync(f.file, 'utf8'));
 assert.equal(saved.feishu.appId, f.raw.feishu.appId);
 assert.equal(saved.dataDir, f.data);
});
test('reading old schema does not migrate it and management writes fail closed',t=>{const f=fixture(t),s=new Store(join(f.data,'bot.sqlite'));s.db.exec('DROP TABLE reconciliations; DROP TABLE card_actions; PRAGMA user_version=1');s.close();const before=readFileSync(join(f.data,'bot.sqlite'));const state=f.manager.state();assert.equal(state.database.schema,1);assert.equal(state.recoveryAvailable,false);for(const read of [()=>f.manager.approvals(),()=>f.manager.detail('N-AAAAAAAAAAAA'),()=>f.manager.browse('tasks'),()=>f.manager.memories()])assert.throws(read,/数据库版本不兼容/);assert.throws(()=>f.manager.cancel('N-AAAAAAAAAAAA',1,'id'),/数据库版本不兼容/);assert.deepEqual(readFileSync(join(f.data,'bot.sqlite')),before);});
test('apply requires confirmation, known running version, current revision and an idle queue',async t=>{
 let actions=0;const f=fixture(t,{status:()=>({running:true,installed:true,registered:true,mode:'background',pid:process.pid}),action:async()=>{actions++;return {};},wait:async()=>true});const rev=f.manager.config().revision;
 await assert.rejects(()=>f.manager.apply(rev,false),/明确确认/);await assert.rejects(()=>f.manager.apply(rev,true),/在线版本/);
 writeFileSync(join(f.data,'health.json'),JSON.stringify({pid:process.pid,managementVersion:2,configRevision:rev}));await assert.rejects(()=>f.manager.apply('stale',true),/配置已变化/);
 const s=new Store(join(f.data,'bot.sqlite'));s.enqueue({key:'busy',messageId:'busy',chatKey:'chat',chatId:'chat',senderId:'alice',text:'task'});await assert.rejects(()=>f.manager.apply(rev,true),/在途/);assert.equal(actions,0);assert.equal(s.db.prepare("SELECT 1 FROM settings WHERE key='maintenance'").get(),undefined);s.close();
});
test('idle apply pauses scheduling and releases maintenance on successful restart',async t=>{
 let actions=0;const f=fixture(t,{status:()=>({running:true,installed:true,registered:true,mode:'background',pid:process.pid}),action:async()=>{actions++;const s=new Store(join(f.data,'bot.sqlite'));assert.ok(s.db.prepare("SELECT 1 FROM settings WHERE key='maintenance'").get());s.close();return {};},wait:async()=>true});const rev=f.manager.config().revision;writeFileSync(join(f.data,'health.json'),JSON.stringify({pid:process.pid,managementVersion:2,configRevision:rev}));assert.equal((await f.manager.apply(rev,true)).ready,true);assert.equal(actions,1);const s=new Store(join(f.data,'bot.sqlite'));assert.equal(s.db.prepare("SELECT 1 FROM settings WHERE key='maintenance'").get(),undefined);s.close();
});
test('local cancel is conditional and idempotent, preserving one cancellation result',t=>{const f=fixture(t),s=new Store(join(f.data,'bot.sqlite'));s.enqueue({key:'task',messageId:'task',chatKey:'chat',chatId:'chat',senderId:'alice',text:'task'});const task=new Tasks(s).create(s.get('task')!,{cwd:f.project,policyHash:'p'});assert.throws(()=>f.manager.cancel(task.id,2,'stale'),/已变化/);f.manager.cancel(task.id,1,'first');assert.deepEqual(f.manager.cancel(task.id,1,'first'),{duplicate:true});assert.equal(new Tasks(s).get(task.id)?.state,'cancelled');assert.equal(s.db.prepare("SELECT COUNT(*) n FROM outbox WHERE kind='result'").get()?.n,1);s.close();});
test('HTTP UI requires one-time bootstrap, cookie and exact origin; credentials never reach state',async t=>{
 const f=fixture(t),ui=await startUi(f.manager);t.after(()=>ui.close());const origin=ui.url,code=ui.entryUrl.split('#')[1];const post=(path:string,body:any,cookie='',source=origin)=>fetch(origin+path,{method:'POST',headers:{'Content-Type':'application/json',Origin:source,...(cookie?{Cookie:cookie}:{})},body:JSON.stringify(body)});
 const malformed=await new Promise<number|undefined>((resolve,reject)=>{const request=httpRequest(origin,{path:'http://[',headers:{Host:new URL(origin).host}},response=>{response.resume();response.once('end',()=>resolve(response.statusCode));});request.once('error',reject);request.end();});assert.equal(malformed,400);
 assert.equal((await fetch(origin+'/api/state')).status,401);const html=await fetch(origin);assert.match(html.headers.get('content-security-policy')??'',/frame-ancestors 'none'/);assert.doesNotMatch(await html.text(),/PRIVATE_TEST_SECRET/);
 assert.match(html.headers.get('content-security-policy')??'',/form-action 'none'/);
 assert.doesNotMatch(await (await fetch(origin)).text(), /data-namo-remote/);
 assert.equal((await post('/api/session',{code},'','https://attacker.invalid')).status,403);const login=await post('/api/session',{code});assert.equal(login.status,200);const cookie=login.headers.get('set-cookie')!;assert.match(cookie,/HttpOnly/);assert.match(cookie,/SameSite=Strict/);assert.equal((await post('/api/session',{code})).status,401);
 const state=await fetch(origin+'/api/state',{headers:{Cookie:cookie}});const text=await state.text();assert.equal(state.status,200);assert.doesNotMatch(text,/PRIVATE_TEST_SECRET|PRIVATE_EXTRA/);const revision=JSON.parse(text).config.revision;
 assert.equal((await post('/api/config',{revision,patch:{concurrency:10}},cookie,'https://attacker.invalid')).status,403);assert.equal(digest(readFileSync(f.file,'utf8')),revision);
 const saved=await post('/api/config',{revision,patch:{concurrency:9}},cookie);assert.equal(saved.status,200);assert.equal(JSON.parse(readFileSync(f.file,'utf8')).concurrency,9);
 assert.equal((await fetch(origin+'/api/state',{headers:{Cookie:cookie,'Sec-Fetch-Site':'cross-site'}})).status,403);
 const diagnostic=await post('/api/diagnose',{},cookie);assert.equal(diagnostic.status,200);assert.match(await diagnostic.text(),/isolated diagnostic/);
});

test('optional remote workbench authenticates on its configured HTTPS origin and revokes only the signed-out session', async t => {
 const f=fixture(t), password=randomBytes(32).toString('hex'), file=join(f.dir,'remote-password');
 const external='https://workbench.example.test:8443', host=new URL(external).host;
 writeFileSync(file,password+'\n',{mode:0o600});
 for (const badOrigin of ['http://workbench.example.test','https://workbench.example.test/ui','https://user@workbench.example.test','https://workbench.example.test/?']) {
   assert.throws(()=>remoteUiOptions(badOrigin,file));
 }
 assert.throws(()=>remoteUiOptions(external,file,'0'));
 chmodSync(file,0o644);
 assert.throws(()=>remoteUiOptions(external,file));
 chmodSync(file,0o600);
 const ui=await startUi(f.manager,{remote:{...remoteUiOptions(external,file),port:0}});
 t.after(()=>ui.close());
 assert.equal(new URL(ui.url).hostname,'127.0.0.1');
 assert.equal(ui.entryUrl,external+'/');
 const request=(path:string,init:{method?:string;headers?:Record<string,string>;body?:URLSearchParams}={})=>new Promise<Response>((resolve,reject)=>{
   const request=httpRequest(ui.url+path,{method:init.method,headers:{
     Host:host,...(init.body?{'Content-Type':'application/x-www-form-urlencoded'}:{}),...init.headers,
   }},response=>{
     const chunks:Buffer[]=[];
     response.on('data',chunk=>chunks.push(chunk));
     response.once('error',reject);
     response.once('end',()=>{
       const headers=new Headers();
       for(const [name,value] of Object.entries(response.headers))for(const item of [value].flat())if(item)headers.append(name,item);
       resolve(new Response(Buffer.concat(chunks),{status:response.statusCode,headers}));
     });
   });
   request.once('error',reject);
   request.end(init.body?.toString());
 });
 const post=(path:string,body?:URLSearchParams,headers:Record<string,string>={})=>request(path,{method:'POST',headers:{Origin:external,...headers},body});
 assert.equal((await fetch(ui.url+'/login')).status,403);
 const guest=await request('/settings?tab=feishu');
 assert.equal(guest.status,303);
 assert.equal(guest.headers.get('location'),'/login?next=%2Fsettings%3Ftab%3Dfeishu');
 const login=await request(guest.headers.get('location')!);
 assert.equal(login.status,200);
 assert.match(login.headers.get('content-security-policy')??'',/font-src 'self'; form-action 'self'/);
 const html=await login.text();
 assert.match(html,/id="password"/);
 assert(!html.includes(password));
 const font=await request('/_namo-remote/caveat-latin-500.woff2');
 assert.equal(font.status,200);
 assert.equal(font.headers.get('content-type'),'font/woff2');
 assert.equal((await request('/api/state')).status,401);
 const form=new URLSearchParams({password});
 assert.equal((await post('/login',form,{Origin:'https://other.example.test'})).status,403);
 assert.equal((await post('/login',new URLSearchParams({password:'wrong'}))).status,401);
 const auth=await post(guest.headers.get('location')!,form);
 assert.equal(auth.status,303);
 assert.equal(auth.headers.get('location'),'/settings?tab=feishu');
 const setCookie=auth.headers.get('set-cookie')!;
 assert.match(setCookie,/^__Host-namo_remote=.*; Path=\/; Max-Age=43200; Secure; HttpOnly; SameSite=Strict$/);
 const Cookie=setCookie.split(';')[0];
 const second=await post('/login?next=%2F%2Fother.example.test',form);
 assert.equal(second.headers.get('location'),'/');
 const otherCookie=second.headers.get('set-cookie')!.split(';')[0];
 assert.match(await (await request('/settings',{headers:{Cookie}})).text(),/data-namo-remote/);
 assert.equal((await request('/api/state',{headers:{Cookie}})).status,200);
 assert.equal((await post('/api/session',undefined,{Cookie})).status,404);
 assert.equal((await post('/api/mcp-oauth-start',undefined,{Cookie})).status,403);
 assert.deepEqual(await (await post('/api/choose-directory',undefined,{Cookie})).json(),{status:'unavailable'});
 assert.equal((await request('/logout',{headers:{Cookie}})).status,405);
 assert.equal((await post('/logout',undefined,{Cookie,Origin:'https://other.example.test'})).status,403);
 const logout=await post('/logout',undefined,{Cookie});
 assert.equal(logout.status,303);
 assert.equal(logout.headers.get('location'),'/login');
 assert.match(logout.headers.get('set-cookie')??'',/^__Host-namo_remote=; Path=\/; Max-Age=0;/);
 assert.equal((await request('/api/state',{headers:{Cookie}})).status,401);
 assert.equal((await request('/api/state',{headers:{Cookie:otherCookie}})).status,200);
 for(let attempt=0;attempt<10;attempt++)assert.equal((await post('/login',new URLSearchParams({password:'wrong'}))).status,401);
 const limited=await post('/login',form);
 assert.equal(limited.status,429);
 assert(Number(limited.headers.get('retry-after'))>0);
});

test('remote workbench stops accepting connections while management cleanup is pending', async t => {
  const { manager } = fixture(t);
  let finishCleanup!: () => void;
  t.mock.method(manager, 'close', () => new Promise<void>(resolve => { finishCleanup = resolve; }));
  const ui = await startUi(manager, { remote: {
    origin: new URL('https://workbench.example.test'), port: 0, passwordDigest: randomBytes(32),
  } });
  const { hostname, port } = new URL(ui.url);
  const openConnection = () => connect(Number(port), hostname);
  const existing = openConnection();
  await once(existing, 'connect');
  const disconnected = once(existing, 'close', { signal: AbortSignal.timeout(5000) }).catch(error => {
    // Closing an accepted socket can send a FIN or a TCP reset.
    if (error.code !== 'ECONNRESET') throw error;
  });
  const closing = ui.close();
  const next = openConnection();
  try {
    await Promise.all([disconnected, assert.rejects(once(next, 'connect'), { code: 'ECONNREFUSED' })]);
  } finally {
    next.destroy();
    existing.destroy();
    finishCleanup();
    await closing;
  }
});

test('directory browser requires a session and returns only directory entries',async t=>{
 const f=fixture(t),ui=await startUi(f.manager);t.after(()=>ui.close());
 mkdirSync(join(f.project,'nested'));writeFileSync(join(f.project,'file.txt'),'content');symlinkSync(join(f.project,'nested'),join(f.project,'link'));
 const endpoint=ui.url+'/api/directories?path='+encodeURIComponent(f.project);
 assert.equal((await fetch(endpoint)).status,401);
 const login=await fetch(ui.url+'/api/session',{method:'POST',headers:{Origin:ui.url,'Content-Type':'application/json'},body:JSON.stringify({code:new URL(ui.entryUrl).hash.slice(1)})});
 const cookie=login.headers.get('set-cookie')!,headers={Cookie:cookie};
 assert.equal((await fetch(endpoint,{headers:{...headers,'Sec-Fetch-Site':'cross-site'}})).status,403);
 const response=await fetch(endpoint,{headers}),listing=await response.json() as {path:string;selectable:boolean;directories:{name:string}[]};
 assert.equal(response.status,200);assert.equal(listing.path,realpathSync(f.project));assert.equal(listing.selectable,true);
 assert.deepEqual(listing.directories.map(item=>item.name),['link','nested']);
 assert.equal((await fetch(ui.url+'/api/directories?path=relative',{headers})).status,400);
 assert.equal((await fetch(ui.url+'/api/directories?path='+encodeURIComponent(join(f.project,'missing')),{headers})).status,400);
 const root=await (await fetch(ui.url+'/api/directories?path=%2F',{headers})).json() as {selectable:boolean};assert.equal(root.selectable,false);
});

test('native directory picker enforces session and origin and distinguishes selection, cancellation and fallback',async t=>{
 const f=fixture(t);let result:{status:'selected';path:string}|{status:'cancelled'|'unavailable'}={status:'selected',path:f.project};
 const ui=await startUi(f.manager,{chooseDirectory:async()=>result});t.after(()=>ui.close());
 const post=(path:string,cookie='',origin=ui.url)=>fetch(ui.url+path,{method:'POST',headers:{Origin:origin,'Content-Type':'application/json',...(cookie?{Cookie:cookie}:{})},body:'{}'});
 assert.equal((await post('/api/choose-directory')).status,401);
 const login=await fetch(ui.url+'/api/session',{method:'POST',headers:{Origin:ui.url,'Content-Type':'application/json'},body:JSON.stringify({code:new URL(ui.entryUrl).hash.slice(1)})});
 const cookie=login.headers.get('set-cookie')!;
 assert.equal((await post('/api/choose-directory',cookie,'https://attacker.invalid')).status,403);
 assert.deepEqual(await (await post('/api/choose-directory',cookie)).json(),{status:'selected',path:realpathSync(f.project)});
 result={status:'cancelled'};assert.deepEqual(await (await post('/api/choose-directory',cookie)).json(),{status:'cancelled'});
 result={status:'unavailable'};assert.deepEqual(await (await post('/api/choose-directory',cookie)).json(),{status:'unavailable'});
 result={status:'selected',path:'/'};assert.equal((await post('/api/choose-directory',cookie)).status,400);
});

test('failed service application clears maintenance and releases the edit lock',async t=>{
 const f=fixture(t,{status:()=>({running:true,installed:true,registered:true,mode:'background',pid:process.pid}),action:async()=>{throw Error('service failed');},wait:async()=>false});
 const rev=f.manager.config().revision;writeFileSync(join(f.data,'health.json'),JSON.stringify({pid:process.pid,managementVersion:2,configRevision:rev}));await assert.rejects(()=>f.manager.apply(rev,true),/service failed/);
 const s=new Store(join(f.data,'bot.sqlite'));assert.equal(s.db.prepare("SELECT 1 FROM settings WHERE key='maintenance'").get(),undefined);s.close();assert.equal(f.manager.save(rev,{concurrency:10}).values.concurrency,10);
});

test('UI serves bundled assets with strict CSP and never exposes source files or private paths',async t=>{
 const f=fixture(t),ui=await startUi(f.manager);t.after(()=>ui.close());
 const response=await fetch(ui.url),html=await response.text(),csp=response.headers.get('content-security-policy')!;
 const nonce=html.match(/name="namo-style-nonce" content="([A-Za-z0-9+/=]+)"/)?.[1];assert.ok(nonce);assert.ok(csp.includes(`'nonce-${nonce}'`));assert.doesNotMatch(csp,/unsafe-inline|unsafe-eval/);
 assert.doesNotMatch(html,/__NAMO_STYLE_NONCE__|PRIVATE_TEST_SECRET|PRIVATE_EXTRA/);assert.match(html,/type="module"/);
 const assets=[...html.matchAll(/(?:src|href)="(\/assets\/[^" ]+)"/g)].map(m=>m[1]);assert.equal(assets.length,4);
 assert.match(csp,/font-src 'self'/);assert.match(html,/rel="icon" type="image\/png" href="\/favicon.png"/);
 for(const path of assets){const asset=await fetch(ui.url+path);assert.equal(asset.status,200);
  if(path.endsWith('.woff2')){assert.equal(asset.headers.get('content-type'),'font/woff2');assert.equal(Buffer.from(await asset.arrayBuffer()).subarray(0,4).toString(),'wOF2');}
  else{assert.match(asset.headers.get('content-type')!,path.endsWith('.css')?/text\/css/:/text\/javascript/);assert.ok((await asset.text()).length>100);}}
 const favicon=await fetch(ui.url+'/favicon.png');assert.equal(favicon.status,200);assert.equal(favicon.headers.get('content-type'),'image/png');assert.deepEqual([...new Uint8Array(await favicon.arrayBuffer()).subarray(0,8)],[137,80,78,71,13,10,26,10]);
 const fallback=await fetch(ui.url+'/favicon.ico',{redirect:'manual'});assert.equal(fallback.status,302);assert.equal(fallback.headers.get('location'),'/favicon.png');
 for(const path of ['/assets/config.local.json','/assets/index.js.map','/assets/%2e%2e%2fconfig.local.json','/assets/missing.js','/assets/missing.woff2'])assert.equal((await fetch(ui.url+path)).status,404);
 assert.equal((await fetch(ui.url+'/src/management.ts')).status,401);assert.equal((await fetch(ui.url+'/api/state')).status,401);
 for(const path of ['/tasks','/sessions','/settings','/profiles','/connections','/changelog']){
  const page=await fetch(ui.url+path),content=await page.text();assert.equal(page.status,200);assert.match(page.headers.get('content-type')!,/text\/html/);
  const pageNonce=content.match(/name="namo-style-nonce" content="([A-Za-z0-9+/=]+)"/)?.[1];assert.ok(pageNonce);assert.ok(page.headers.get('content-security-policy')!.includes(`'nonce-${pageNonce}'`));
  assert.match(content,/type="module"/);assert.doesNotMatch(content,/__NAMO_STYLE_NONCE__|PRIVATE_TEST_SECRET|PRIVATE_EXTRA/);
 }
 const login=await fetch(ui.url+'/api/session',{method:'POST',headers:{Origin:ui.url,'Content-Type':'application/json'},body:JSON.stringify({code:new URL(ui.entryUrl).hash.slice(1)})}),cookie=login.headers.get('set-cookie')!;
 for(const path of ['/settings/missing','/missing','/api/missing','/src/management.ts'])assert.equal((await fetch(ui.url+path,{headers:{Cookie:cookie}})).status,404);
 const second=await (await fetch(ui.url)).text();assert.ok(!second.includes(nonce));
});

test('profile management uses configured identity and cannot change pairing, permissions or config',t=>{
 const f=fixture(t),before=readFileSync(f.file,'utf8'),state=f.manager.profiles();
 assert.equal(state.available,true);assert.equal(state.entries[0].userId,'alice');assert.equal(state.entries[0].version,0);
 const saved=f.manager.saveProfile(state.configRevision,'alice',0,{name:'小七',language:'zh-cn',timezone:'UTC'});
 assert.equal(saved.language,'zh-CN');assert.equal(saved.changes[0].source,'local-owner');
 assert.equal(readFileSync(f.file,'utf8'),before);
 assert.throws(()=>f.manager.saveProfile(state.configRevision,'unknown',0,{name:'x'}),/已配对/);
 assert.throws(()=>f.manager.saveProfile(state.configRevision,'alice',1,{allowedUserIds:['attacker']}),/只能修改/);
 assert.throws(()=>f.manager.saveProfile(state.configRevision,'alice',1,{name:f.raw.feishu.appSecret}),/凭据/);
 assert.throws(()=>f.manager.saveProfile(state.configRevision,'alice',0,{name:'stale'}),/已被修改/);
 assert.equal(f.manager.profiles().entries[0].name,'小七');
 f.manager.save(f.manager.config().revision,{concurrency:9});
 assert.throws(()=>f.manager.saveProfile(state.configRevision,'alice',1,{name:'wrong-config'}),/应用配置已变化/);
});

test('profile UI reads old schemas without migrating and refuses data from another app',t=>{
 const f=fixture(t),s=new Store(join(f.data,'bot.sqlite'));s.bindAccount('another-app');s.close();
 assert.equal(f.manager.profiles().available,false);assert.deepEqual(f.manager.profiles().entries,[]);
 assert.throws(()=>f.manager.saveProfile(f.manager.config().revision,'alice',0,{name:'x'}),/不匹配/);
 const old=new Store(join(f.data,'bot.sqlite'));old.db.exec('DROP TABLE user_profiles; DROP TABLE profile_changes; PRAGMA user_version=2');old.close();
 const before=readFileSync(join(f.data,'bot.sqlite'));assert.equal(f.manager.profiles().available,false);
 assert.throws(()=>f.manager.saveProfile(f.manager.config().revision,'alice',0,{name:'x'}),/数据库版本不兼容/);
 assert.deepEqual(readFileSync(join(f.data,'bot.sqlite')),before);
});

test('profile endpoint retains authentication, origin and conflict guards',async t=>{
 const f=fixture(t),ui=await startUi(f.manager);t.after(()=>ui.close());const rev=f.manager.config().revision;
 const post=(path:string,input:unknown,cookie='',origin=ui.url)=>fetch(ui.url+path,{method:'POST',headers:{Origin:origin,'Content-Type':'application/json',Cookie:cookie},body:JSON.stringify(input)});
 const patch={configRevision:rev,userId:'alice',version:0,patch:{name:'小七'}};
 assert.equal((await post('/api/profiles',patch)).status,401);
 const login=await post('/api/session',{code:new URL(ui.entryUrl).hash.slice(1)}),cookie=login.headers.get('set-cookie')!;
 assert.equal((await post('/api/profiles',patch,cookie,'https://attacker.invalid')).status,403);
 assert.equal((await post('/api/profiles',patch,cookie)).status,200);
 assert.equal((await post('/api/profiles',{...patch,patch:{name:'stale'}},cookie)).status,409);
 assert.equal(f.manager.profiles().entries[0].name,'小七');
});

const githubCredential = 'management-fixture-private-token-52941';
const githubScope = {repositories:['octo-org/private-app'],allowedUserIds:['alice']};

test('GitHub credential saves preserve empty values, scope and unrelated settings; clearing is explicit',t=>{
 const f=fixture(t),initial=f.manager.config();
 assert.equal(initial.github.credentialConfigured,false);
 const saved=f.manager.save(initial.revision,{github:githubScope,newGithubToken:githubCredential});
 assert.deepEqual(saved.github,{...githubScope,credentialConfigured:true,credentialSource:'token'});
 assert.equal(JSON.parse(readFileSync(f.file,'utf8')).github.token,githubCredential);
 assert.equal(JSON.parse(readFileSync(f.file,'utf8')).custom.keep,'untouched');
 assert.equal(JSON.parse(readFileSync(f.file,'utf8')).feishu.appSecret,f.raw.feishu.appSecret);
 assert.equal(JSON.stringify(saved).includes(githubCredential),false);
 const unchanged=f.manager.save(saved.revision,{github:githubScope,newGithubToken:'',concurrency:9});
 assert.equal(JSON.parse(readFileSync(f.file,'utf8')).github.token,githubCredential);
 assert.equal(unchanged.github.credentialConfigured,true);
 const beforeConflict=readFileSync(f.file,'utf8');
 assert.throws(()=>f.manager.save(initial.revision,{newGithubToken:'stale-fixture-token'}),error=>error instanceof ManagementError&&error.status===409);
 assert.equal(readFileSync(f.file,'utf8'),beforeConflict);
 const cleared=f.manager.save(unchanged.revision,{newGithubToken:'',clearGithubToken:true});
 assert.deepEqual(cleared.github,{...githubScope,credentialConfigured:false,credentialSource:'none'});
 const raw=JSON.parse(readFileSync(f.file,'utf8'));
 assert.equal(Object.hasOwn(raw.github,'token'),false);assert.equal(Object.hasOwn(raw.github,'tokenEnv'),false);
 assert.deepEqual(raw.github.repositories,githubScope.repositories);assert.deepEqual(raw.github.allowedUserIds,['alice']);
});

test('GitHub environment credentials can be retained, replaced or cleared without exposing the resolved value',t=>{
 const envName='NAMO_GITHUB_MANAGEMENT_TEST',previous=process.env[envName],envCredential='environment-fixture-token-88425';
 process.env[envName]=envCredential;
 t.after(()=>{if(previous===undefined)delete process.env[envName];else process.env[envName]=previous;});
 const f=fixture(t);writeFileSync(f.file,JSON.stringify({...f.raw,github:{...githubScope,tokenEnv:envName}}));
 const initial=f.manager.config();
 assert.deepEqual(initial.github,{...githubScope,credentialConfigured:true,credentialSource:'environment',tokenEnv:envName});
 assert.equal(JSON.stringify(f.manager.state()).includes(envCredential),false);
 const retained=f.manager.save(initial.revision,{newGithubToken:''});
 assert.equal(retained.github.credentialSource,'environment');
 assert.equal(JSON.parse(readFileSync(f.file,'utf8')).github.tokenEnv,envName);
 const replaced=f.manager.save(retained.revision,{newGithubToken:githubCredential});
 const raw=JSON.parse(readFileSync(f.file,'utf8'));
 assert.equal(raw.github.token,githubCredential);assert.equal(Object.hasOwn(raw.github,'tokenEnv'),false);
 assert.equal(replaced.github.credentialSource,'token');assert.equal(JSON.stringify(replaced).includes(githubCredential),false);
 writeFileSync(f.file,JSON.stringify({...raw,github:{...githubScope,tokenEnv:envName}}));
 const cleared=f.manager.save(f.manager.config().revision,{clearGithubToken:true});
 assert.equal(cleared.github.credentialConfigured,false);assert.equal(cleared.github.credentialSource,'none');
 assert.equal(Object.hasOwn(JSON.parse(readFileSync(f.file,'utf8')).github,'tokenEnv'),false);
 assert.equal(process.env[envName],envCredential,'clearing configuration never mutates the environment');
});

test('GitHub configuration HTTP saves reject stale revisions and unpaired users without echoing credentials',async t=>{
 const f=fixture(t),ui=await startUi(f.manager);t.after(()=>ui.close());
 const post=(path:string,body:unknown,cookie='')=>fetch(ui.url+path,{method:'POST',headers:{Origin:ui.url,'Content-Type':'application/json',Cookie:cookie},body:JSON.stringify(body)});
 const login=await post('/api/session',{code:new URL(ui.entryUrl).hash.slice(1)}),cookie=login.headers.get('set-cookie')!;
 const revision=f.manager.config().revision;
 const saved=await post('/api/config',{revision,patch:{github:githubScope,newGithubToken:githubCredential}},cookie);
 assert.equal(saved.status,200);assert.equal((await saved.text()).includes(githubCredential),false);
 const before=readFileSync(f.file,'utf8'),current=f.manager.config().revision;
 const stale=await post('/api/config',{revision,patch:{clearGithubToken:true}},cookie);
 assert.equal(stale.status,409);assert.equal((await stale.text()).includes(githubCredential),false);
 for(const patch of [
  {github:{...githubScope,allowedUserIds:['unpaired-user']},newGithubToken:githubCredential},
  {github:{...githubScope,token:githubCredential}},
  {newGithubToken:githubCredential+'\ninvalid'},
  {newGithubToken:githubCredential,clearGithubToken:true},
 ]){
  const rejected=await post('/api/config',{revision:current,patch},cookie);
  assert.ok(rejected.status>=400&&rejected.status<500);
  assert.equal((await rejected.text()).includes(githubCredential),false);
  assert.equal(readFileSync(f.file,'utf8'),before);
 }
 const state=await fetch(ui.url+'/api/state',{headers:{Cookie:cookie}});
 assert.equal(state.status,200);assert.equal((await state.text()).includes(githubCredential),false);
});

test('configured GitHub credentials are redacted from historical task errors, diagnostics and profiles',async t=>{
 const f=fixture(t,{diagnose:async()=>[{id:'fixture',status:'fail',message:`failure ${githubCredential}`,next:githubCredential}]});
 f.manager.save(f.manager.config().revision,{github:githubScope,newGithubToken:githubCredential});
 const s=new Store(join(f.data,'bot.sqlite'));
 s.enqueue({key:'github-history',messageId:'github-history',chatKey:'chat',chatId:'chat',senderId:'alice',text:`Check ${githubCredential}`});
 const task=new Tasks(s).create(s.get('github-history')!,{cwd:f.project,policyHash:'p'});
 s.db.prepare("UPDATE tasks SET state='failed',error=? WHERE id=?").run(githubCredential,task.id);
 s.db.prepare("UPDATE inbox SET state='delivery_unknown',error=? WHERE key='github-history'").run(githubCredential);
 s.addOutput('github-history','result',`private result ${githubCredential}`);
 s.db.prepare("UPDATE outbox SET state='unknown',error=? WHERE inboxKey='github-history'").run(githubCredential);
 new Profiles(s,{channel:'feishu',appId:f.raw.feishu.appId,userId:'alice'}).update(0,{name:githubCredential},{source:'local-owner'});
 s.close();
 const outputs=[f.manager.state(),f.manager.detail(task.id),f.manager.profiles(),await f.manager.diagnose()];
 for(const output of outputs)assert.equal(JSON.stringify(output).includes(githubCredential),false);
 assert.throws(()=>f.manager.saveProfile(f.manager.config().revision,'alice',1,{name:githubCredential}),error=>{
  assert.ok(error instanceof ManagementError);assert.match(error.message,/凭据/);assert.equal(error.message.includes(githubCredential),false);return true;
 });
});

const git = existsSync('/usr/bin/git') ? '/usr/bin/git' : realpathSync(execFileSync('/usr/bin/which', ['git'], { encoding: 'utf8' }).trim());
function command(cwd: string, args: string[], env: NodeJS.ProcessEnv = process.env): string { return execFileSync(git, args, { cwd, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'], env }).trim(); }

test('workbench push executes on submission and retains target, origin, stale-state and replay checks', async t => {
  const root = mkdtempSync(join(tmpdir(), 'namo-approval-ui-')); t.after(() => rmSync(root, { recursive: true, force: true }));
  const testEnv = { ...process.env, GIT_CONFIG_NOSYSTEM: '1', GIT_CONFIG_GLOBAL: '/dev/null', NAMO_LANG: 'en' };
  // The HTTP server runs in-process; isolate real Git from personal filters/helpers.
  const testGit = join(root, 'git-isolated');
  writeFileSync(testGit, '#!/bin/sh\nexec /usr/bin/env GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null ' + JSON.stringify(git) + ' \"$@\"\n'); chmodSync(testGit, 0o700);
  const repo = join(root, 'repo'), bare = join(root, 'remote.git'); mkdirSync(repo);
  command(root, ['init', '--bare', bare], testEnv); command(repo, ['init'], testEnv); command(repo, ['config', 'user.name', 'Test'], testEnv); command(repo, ['config', 'user.email', 'test@example.invalid'], testEnv);
  writeFileSync(join(repo, 'file.txt'), 'ui\n'); command(repo, ['add', '.'], testEnv); command(repo, ['commit', '-m', 'ui commit'], testEnv); command(repo, ['remote', 'add', 'origin', bare], testEnv);
  const file = join(root, 'config.json'), raw = initialConfig(file, file.slice(0, file.lastIndexOf('/'))); raw.feishu.appId = 'cli_test'; raw.feishu.appSecret = 'test-only'; raw.feishu.allowedUserIds = ['ou_owner'];
  raw.codex.directories=[realpathSync(repo)]; raw.gitApprovals = { gitBin: testGit, maxTtlMs: 900000, remotes: [{ name: 'origin', url: bare, transport: 'local-test' }] }; atomicJson(file, raw);
  const store = new Store(join(raw.dataDir, 'bot.sqlite')); const message: Incoming = { key: 'instruction', messageId: 'm1', chatKey: 'chat', chatId: 'chat', senderId: 'ou_owner', text: 'work' };
  store.enqueue(message); const task = new Tasks(store).create(store.get(message.key)!, { cwd: realpathSync(root), directories:[realpathSync(repo)], policyHash: policyHash(loadConfig(file).codex) }); store.db.prepare("UPDATE tasks SET state='succeeded' WHERE id=?").run(task.id); store.close();
  const manager=new Management(file,{status:()=>({running:false,mode:'stopped'})});
  const ui=await startUi(manager);t.after(()=>ui.close());
  const headers={Origin:ui.url,'Content-Type':'application/json','Accept-Language':'en'};
  assert.equal((await fetch(ui.url+'/api/approvals')).status,401);
  const login=await fetch(ui.url+'/api/session',{method:'POST',headers,body:JSON.stringify({code:new URL(ui.entryUrl).hash.slice(1)})});
  const cookie=login.headers.get('set-cookie')!;
  const get=async()=>await (await fetch(ui.url+'/api/approvals',{headers:{Cookie:cookie}})).json() as any;
  const post=(input:object,origin=ui.url)=>fetch(ui.url+'/api/approvals',{method:'POST',headers:{...headers,Origin:origin,Cookie:cookie},body:JSON.stringify(input)});
  const view=await get();assert.equal(view.configured,true);assert.deepEqual(view.remotes,['origin']);assert.deepEqual(view.items,[]);
  const request={action:'push',directory:realpathSync(repo),taskId:task.id,remote:'origin',ref:'refs/heads/main',configRevision:view.configRevision,confirmed:true};
  assert.equal((await post({...request,directory:undefined})).status,409,'a repository must be chosen independently of the task scratch directory');
  assert.equal((await post({...request,directory:realpathSync(root)})).status,409,'a parent outside the whitelist cannot become a push target');
  const response=await post(request);assert.equal(response.status,200,await response.clone().text());const preview=await response.json() as any;
  assert.equal(preview.taskId,task.id);assert.equal(preview.remote,'origin');assert.equal('url' in preview,false);
  assert.equal(preview.headSha,command(repo,['rev-parse','HEAD'],testEnv));
  const action=(name:string,record:any,confirmed:unknown=true)=>({action:name,id:record.id,revision:record.revision,configRevision:manager.config().revision,confirmed});
  assert.equal((await post(action('approve',preview,false))).status,400);
  assert.equal((await post(action('approve',preview,'true'))).status,400);
  assert.equal((await post({...action('approve',preview),revision:999})).status,409);
  assert.equal((await post(action('approve',preview),'https://attacker.invalid')).status,403);
  const legacyPreview=await post({...request,action:'request'});assert.equal(legacyPreview.status,200);assert.equal((await legacyPreview.json()).state,'pending');
  assert.equal(preview.state,'succeeded');
  assert.equal(command(bare,['rev-parse','refs/heads/main'],testEnv),command(repo,['rev-parse','HEAD'],testEnv));
  assert.equal((await post(action('execute',preview))).status,409);
  const before=readFileSync(join(raw.dataDir,'bot.sqlite'));
  assert.equal((await get()).items.find((item:any)=>item.id===preview.id).state,'succeeded');
  assert.deepEqual(readFileSync(join(raw.dataDir,'bot.sqlite')),before,'queries do not mutate approval records');
  raw.codex.networkAccess=false;atomicJson(file,raw);
  const changed=await post({...request,configRevision:manager.config().revision});assert.equal(changed.status,409);
  assert.match(await changed.text(),/permissions changed/i);
  assert.equal((await post(request)).status,409,'configuration revisions remain binding');
});

test('logs are bounded, redacted and never follow symlinks', t => {
  const root=mkdtempSync(join(tmpdir(),'namo-logs-'));t.after(()=>rmSync(root,{recursive:true,force:true}));
  const redact=(text:string)=>text.replaceAll('TEST_SECRET','[redacted]');
  assert.equal(serviceLogs(root,redact)[0].status,'missing');
  writeFileSync(join(root,'service.log'),'old\n'.repeat(30000)+'TEST_SECRET\nlatest\n');
  const secret=join(root,'private');writeFileSync(secret,'DO_NOT_READ');symlinkSync(secret,join(root,'service.error.log'));
  const logs=serviceLogs(root,redact);
  assert.equal(logs[0].truncated,true);assert.equal(logs[0].text.split('\n').length,80);assert.match(logs[0].text,/\[redacted\]\nlatest$/);
  assert.equal(logs[1].status,'unavailable');assert.doesNotMatch(JSON.stringify(logs),/TEST_SECRET|DO_NOT_READ/);
});

test('workbench logs, source inspection and optional inference share local authorization', async t => {
  const root=mkdtempSync(join(tmpdir(),'namo-operations-'));t.after(()=>rmSync(root,{recursive:true,force:true}));
  const file=join(root,'config.json'),raw=initialConfig(file, file.slice(0, file.lastIndexOf('/')));raw.feishu.appId='operations';raw.feishu.appSecret='FAKE_RUNTIME_SECRET';atomicJson(file,raw);mkdirSync(raw.dataDir,{recursive:true});
  writeFileSync(join(raw.dataDir,'service.log'),'FAKE_RUNTIME_SECRET logged');
  const source=join(root,'openclaw.json');writeFileSync(source,JSON.stringify({meta:{lastTouchedVersion:'2026.10.6'},channels:{feishu:{appId:'fixture_1234',appSecret:'FAKE_SOURCE_SECRET'}}}));
  const modes:boolean[]=[];
  const manager=new Management(file,{status:()=>({running:false}),diagnose:async(_file,live)=>{modes.push(!!live);return [{id:'test',status:'ok',message:'fixture'}];}});
  const ui=await startUi(manager);t.after(()=>ui.close());
  assert.equal((await fetch(ui.url+'/api/logs')).status,401);
  const headers={Origin:ui.url,'Content-Type':'application/json'};
  const login=await fetch(ui.url+'/api/session',{method:'POST',headers,body:JSON.stringify({code:new URL(ui.entryUrl).hash.slice(1)})});
  const cookie=login.headers.get('set-cookie')!;
  const post=(path:string,input:object,origin=ui.url)=>fetch(ui.url+path,{method:'POST',headers:{...headers,Cookie:cookie,Origin:origin},body:JSON.stringify(input)});
  const logs=await fetch(ui.url+'/api/logs?path='+encodeURIComponent(source),{headers:{Cookie:cookie}});
  assert.equal(logs.status,200);assert.doesNotMatch(await logs.text(),/FAKE_RUNTIME_SECRET|FAKE_SOURCE_SECRET/);
  assert.equal((await post('/api/diagnose',{live:true})).status,400);assert.deepEqual(modes,[]);
  assert.equal((await post('/api/diagnose',{})).status,200);
  assert.equal((await post('/api/diagnose',{live:true,confirmed:true})).status,200);assert.deepEqual(modes,[false,true]);
  const before=readFileSync(file,'utf8');
  assert.equal((await post('/api/migration-inspect',{sourceFile:source,sourceInstanceId:'fixture'},'https://attacker.invalid')).status,403);
  const inspected=await post('/api/migration-inspect',{sourceFile:source,sourceInstanceId:'fixture'});
  assert.equal(inspected.status,200);const text=await inspected.text();assert.doesNotMatch(text,/FAKE_SOURCE_SECRET|fixture_1234/);assert.equal(JSON.parse(text).applications.length,1);
  assert.equal(readFileSync(file,'utf8'),before);assert.equal((await post('/api/migration-inspect',{sourceFile:'relative',sourceInstanceId:'fixture'})).status,400);
});

test('CLI update controls require local authentication, exact origin, and current configuration',async t=>{
 const f=fixture(t),fake=join(f.dir,'fake-codex');
 writeFileSync(fake,'#!/bin/sh\nprintf "codex-cli 0.154.0\\n"\n',{mode:0o700});
 writeFileSync(f.file,JSON.stringify({...f.raw,codex:{...f.raw.codex,bin:fake}}));
 const ui=await startUi(f.manager);t.after(()=>ui.close());
 const revision=f.manager.config().revision;
 const post=(body:any,cookie='',origin=ui.url)=>fetch(ui.url+'/api/codex-update',{method:'POST',headers:{'Content-Type':'application/json',Origin:origin,...(cookie?{Cookie:cookie}:{})},body:JSON.stringify(body)});
 assert.equal((await fetch(ui.url+'/api/codex-update')).status,401);
 assert.equal((await post({action:'automatic',enabled:true,configRevision:revision})).status,401);
 const login=await fetch(ui.url+'/api/session',{method:'POST',headers:{Origin:ui.url,'Content-Type':'application/json'},body:JSON.stringify({code:new URL(ui.entryUrl).hash.slice(1)})});
 const cookie=login.headers.get('set-cookie')!;
 assert.equal((await post({action:'automatic',enabled:true,configRevision:revision},cookie,'https://attacker.invalid')).status,403);
 assert.equal((await post({action:'automatic',enabled:true,configRevision:'stale'},cookie)).status,409);
 const enabled=await post({action:'automatic',enabled:true,configRevision:revision},cookie);
 assert.equal(enabled.status,200);assert.equal((await enabled.json() as any).automatic,true);
 const status=await fetch(ui.url+'/api/codex-update',{headers:{Cookie:cookie}}),value=await status.json() as any;
 assert.equal(value.currentVersion,'0.154.0');assert.equal(value.managed,false);
 assert.doesNotMatch(JSON.stringify(value),/PRIVATE_TEST_SECRET|PRIVATE_EXTRA|fake-codex/);
 assert.equal((await post({action:'automatic',enabled:'yes',configRevision:revision},cookie)).status,409);
 assert.equal((await post({action:'exec',configRevision:revision},cookie)).status,409);
 assert.equal((await post({action:'automatic',enabled:false,configRevision:revision},cookie)).status,200);
 rmSync(fake);
 const missing=await post({action:'upgrade',configRevision:revision},cookie);
 assert.equal(missing.status,409);assert.deepEqual(await missing.json(),{error:'update_cli_unavailable'});
 const after=await fetch(ui.url+'/api/codex-update',{headers:{Cookie:cookie}});
 assert.equal((await after.json() as any).currentVersion,null);
});

test('Claude release checks read a bounded version from the official release source', async () => {
  assert.equal(await fetchLatestClaudeVersion(async (url, options) => {
    assert.equal(url, 'https://downloads.claude.ai/claude-code-releases/latest');
    assert.equal(options?.redirect, 'error');
    return new Response('2.1.331\n');
  }), '2.1.331');
  for (const body of ['2.1.331-beta', '1'.repeat(33), '<html>unavailable</html>']) {
    await assert.rejects(fetchLatestClaudeVersion(async () => new Response(body)), /update_check_failed/);
  }
});

test('Claude maintenance checks releases, persists opt-in and upgrades the native launcher only when idle', async t => {
  const f = fixture(t), launcher = join(f.dir, '.local', 'bin', 'claude');
  const versions = join(f.dir, '.local', 'share', 'claude', 'versions');
  const current = join(versions, '2.1.100'), next = join(versions, '2.1.331');
  mkdirSync(versions, { recursive: true }); mkdirSync(join(f.dir, '.local', 'bin'), { recursive: true });
  writeFileSync(current, `#!/bin/sh
case "$1" in
  --version) echo '2.1.100 (Claude Code)' ;;
  update)
    test "$CLAUDE_CONFIG_DIR" = "$HOME/.claude" && test "$HOME" -ef . || exit 1
    remaining=50
    until test -e "$PWD/release-update"; do
      test "$remaining" -gt 0 || exit 1
      remaining=$((remaining - 1))
      /bin/sleep 0.1
    done
    /bin/ln -sfn "$PWD/.local/share/claude/versions/2.1.331" "$PWD/.local/bin/claude"
    ;;
  *) exit 1 ;;
esac
`, { mode: 0o700 });
  writeFileSync(next, '#!/bin/sh\ncase "$1" in\n  --version) echo "2.1.331 (Claude Code)" ;;\n  *) echo PRIVATE_UPDATE_OUTPUT >&2; exit 1 ;;\nesac\n', { mode: 0o700 });
  symlinkSync(current, launcher);
  writeFileSync(f.file, JSON.stringify({ ...f.raw, agents: { profiles: {
    claude: { adapter: 'claude', enabled: true, bin: launcher },
    duplicate: { adapter: 'claude', enabled: true, bin: launcher },
    pinned: { adapter: 'claude', enabled: true, bin: current },
    missing: { adapter: 'claude', enabled: false, bin: join(f.dir, 'missing-claude') },
  } } }));
  let published = '2.1.331', stable = '2.1.99', now = 1000, stableChecks = 0;
  const newUpdater = () => new ClaudeUpdates(f.dir, async () => published, async () => { stableChecks++; return stable; }, () => now);
  const updater = newUpdater(), receiver = newUpdater(), restarted = newUpdater();
  const manager = new Management(f.file, { claudeUpdates: updater });
  const config = loadConfig(f.file), store = new Store(join(f.data, 'bot.sqlite'));
  const ui = await startUi(manager);
  try {
    const path = ui.url + '/api/claude-update', revision = manager.config().revision;
    assert.equal((await fetch(path)).status, 401);
    const login = await fetch(ui.url + '/api/session', { method: 'POST', headers: { Origin: ui.url, 'Content-Type': 'application/json' },
      body: JSON.stringify({ code: new URL(ui.entryUrl).hash.slice(1) }) });
    const headers = { Cookie: login.headers.get('set-cookie')! };
    const post = (profileId: string, configRevision = revision, Origin = ui.url, endpoint = path, enabled?: unknown) => fetch(endpoint, { method: 'POST',
      headers: { ...headers, Origin, 'Content-Type': 'application/json' }, body: JSON.stringify({ profileId, configRevision, enabled }) });
    const status = async () => await (await fetch(path, { headers })).json() as import('../src/ui-contract.js').ClaudeUpdateStatus[];
    assert.deepEqual((await status()).map(value => [value.profileId, value.currentVersion, value.updateSupported]), [
      ['claude', '2.1.100', true], ['pinned', '2.1.100', false], ['missing', null, false],
    ]);
    assert.equal((await post('claude', revision, 'https://attacker.invalid')).status, 403);
    assert.deepEqual(await (await post('claude', 'stale')).json(), { error: 'update_config_changed' });
    for (const profileId of ['missing', 'pinned']) {
      const rejected = await post(profileId);
      assert.equal(rejected.status, 409);
      assert.deepEqual(await rejected.json(), { error: 'update_cli_unavailable' });
    }
    const check = () => post('claude', revision, ui.url, path + '/check');
    assert.equal((await check()).status, 200);
    const [checked, pinned] = await status();
    assert.equal(checked.currentVersion, '2.1.100');
    assert.equal(checked.latestVersion, '2.1.331');
    assert.ok(checked.checkedAt);
    assert.equal(checked.updateAvailable, true);
    assert.equal(checked.state, 'idle');
    assert.equal(pinned.latestVersion, null);
    assert.equal(checked.automatic, false);
    const automatic = (enabled: unknown, profileId = 'claude') => post(profileId, revision, ui.url, path + '/automatic', enabled);
    await receiver.tick(config, revision);
    assert.equal(stableChecks, 0);
    assert.deepEqual(await (await automatic(true, 'pinned')).json(), { error: 'update_cli_unavailable' });
    assert.deepEqual(await (await automatic('yes')).json(), { error: 'update_action_invalid' });
    assert.equal((await automatic(true)).status, 200);
    assert.equal((await receiver.status(config))[0].automatic, true);
    const previousPath = process.env.PATH, previousConfig = readFileSync(f.file, 'utf8');
    try {
      process.env.PATH = [join(f.dir, '.local', 'bin'), previousPath].filter(Boolean).join(delimiter);
      writeFileSync(f.file, JSON.stringify({ ...f.raw, agents: { profiles: {
        renamed: { adapter: 'claude', bin: 'claude', enabled: true },
      } } }));
      const byName = loadConfig(f.file), renamedRevision = manager.config().revision;
      assert.equal((await receiver.status(byName))[0].automatic, true);
      await receiver.action('automatic', byName, 'renamed', renamedRevision, false);
      assert.equal((await receiver.status(byName))[0].automatic, false);
      await receiver.action('automatic', byName, 'renamed', renamedRevision, true);
    } finally {
      writeFileSync(f.file, previousConfig);
      if (previousPath === undefined) delete process.env.PATH;
      else process.env.PATH = previousPath;
    }
    await receiver.tick(config, revision);
    assert.equal((await status())[0].state, 'idle');
    assert.equal((await status())[0].currentVersion, '2.1.100');
    stable = published;
    await receiver.tick(config, revision);
    assert.equal(stableChecks, 1);
    now += 86_400_000;
    const queued = { key: 'queued', messageId: 'queued', chatKey: 'chat', chatId: 'chat', senderId: 'alice', text: 'task' };
    store.enqueue(queued);
    await receiver.tick(config, revision);
    assert.equal((await status())[0].state, 'deferred');
    assert.deepEqual(await (await post('claude')).json(), { error: 'update_queue_busy' });
    await receiver.tick(config, revision);
    assert.equal(stableChecks, 2);
    store.claim(queued.key); store.finish(queued.key, 'done');
    const output = store.nextOutput()!; store.sending(output.id); store.sent(output.id, 'test-result');
    await restarted.tick(config, revision);
    assert.equal((await status())[0].state, 'updating');
    assert.ok(store.db.prepare("SELECT 1 FROM settings WHERE key='maintenance'").get());
    assert.deepEqual(await (await post('claude')).json(), { error: 'update_busy' });
    writeFileSync(join(f.dir, 'release-update'), '');
    await restarted.settled();
    const updated = await status();
    assert.equal(updated[0].currentVersion, '2.1.331');
    assert.equal(updated[0].state, 'updated');
    assert.equal(updated[0].updateAvailable, false);
    assert.equal(updated[1].currentVersion, '2.1.100');
    assert.equal(store.db.prepare("SELECT 1 FROM settings WHERE key='maintenance'").get(), undefined);
    assert.equal((await post('claude')).status, 200);
    assert.equal((await status())[0].state, 'updated');
    assert.equal((await automatic(false)).status, 200);
    now += 86_400_000;
    await restarted.tick(config, revision);
    assert.equal(stableChecks, 3);
    published = '2.1.332';
    assert.equal((await check()).status, 200);
    assert.equal((await post('claude')).status, 200);
    await updater.settled();
    const failed = await status();
    assert.equal(failed[0].state, 'failed');
    assert.equal(failed[0].currentVersion, '2.1.331');
    assert.doesNotMatch(JSON.stringify(failed), /PRIVATE_UPDATE_OUTPUT|namo-ui-/);
    assert.equal(store.db.prepare("SELECT 1 FROM settings WHERE key='maintenance'").get(), undefined);

    await automatic(true);
    const replaced = new ClaudeUpdates(f.dir, async () => published, async () => {
      const external = join(f.dir, 'external-cli');
      writeFileSync(external, '#!/bin/sh\nif [ "$1" = update ]; then touch "$PWD/external-updated"; fi\n', { mode: 0o700 });
      rmSync(launcher); symlinkSync(external, launcher);
      return published;
    }, () => now);
    await assert.rejects(replaced.tick(config, revision), /update_cli_unavailable/);
    await replaced.close();
    assert.equal(store.db.prepare("SELECT 1 FROM settings WHERE key='maintenance'").get(), undefined);
    assert.equal(existsSync(join(f.dir, 'external-updated')), false);
  } finally { await Promise.all([ui.close(), receiver.close(), restarted.close()]); store.close(); }
});

test('scheduled task list is authenticated, paginated, redacted and read-only',async t=>{
 const f=fixture(t);assert.deepEqual(f.manager.browse('schedules'),{items:[],total:0,page:1,pageSize:25,pages:1});
 const s=new Store(join(f.data,'bot.sqlite'));
 s.enqueue({key:'schedule-source',messageId:'msg',chatKey:'chat',chatId:'chat',senderId:'alice',text:'create'});
 for(let n=0;n<54;n++)s.db.prepare('INSERT INTO schedules VALUES(?,?,?,?,?,?,?,?,?,?,?,?)').run(`S-${String(n).padStart(12,'0')}`,'alice','chat','chat','schedule-source',n%2?'task':'reminder',`item ${n} PRIVATE_TEST_SECRET_7381`,n%2?86400000:null,200000+n,n===53?'deleted':n===52?'paused':'active',null,100000+n);
 s.close();
 const ui=await startUi(f.manager);t.after(()=>ui.close());
 assert.equal((await fetch(ui.url+'/api/schedules')).status,401);
 const login=await fetch(ui.url+'/api/session',{method:'POST',headers:{Origin:ui.url,'Content-Type':'application/json'},body:JSON.stringify({code:new URL(ui.entryUrl).hash.slice(1)})});
 const headers={Cookie:login.headers.get('set-cookie')!};
 const first=await (await fetch(ui.url+'/api/schedules?page=1&pageSize=25',{headers})).json() as any;
 assert.equal(first.total,53);assert.equal(first.items.length,25);assert.equal(first.items[0].state,'paused');
 assert.doesNotMatch(JSON.stringify(first),/PRIVATE_TEST_SECRET_7381|sourceKey|chatKey|binding/);
 const third=await (await fetch(ui.url+'/api/schedules?page=3&pageSize=25',{headers})).json() as any;
 assert.equal(third.items.length,3);assert.equal(new Set([...first.items,...third.items].map((x:any)=>x.id)).size,28);
 assert.equal((await fetch(ui.url+'/api/schedules?pageSize=101',{headers})).status,400);
 const after=new Store(join(f.data,'bot.sqlite'),true);assert.equal(after.db.prepare("SELECT COUNT(*) n FROM schedules WHERE state='paused'").get()?.n,1);after.close();
});

test('MCP authorization result pages are localized, nonce-styled and do not reflect input',async t=>{
 const f=fixture(t),ui=await startUi(f.manager);t.after(()=>ui.close());
 const shell=await (await fetch(ui.url+'/',{headers:{Cookie:'namo_ui_theme=dark'}})).text();assert.match(shell,/<html lang="en" data-theme="dark">/);
 for(const language of ['zh-CN','en']){
  const headers={'Accept-Language':language};
  const preparing=await fetch(ui.url+'/oauth-preparing',{headers});const waiting=await preparing.text();
  assert.equal(preparing.status,200);assert.match(waiting,language==='en'?/Preparing authorization/:/正在准备登录授权/);
  const waitingNonce=/style nonce="([^"]+)"/.exec(waiting)?.[1];assert.ok(waitingNonce);assert.ok(preparing.headers.get('content-security-policy')?.includes(`'nonce-${waitingNonce}'`));
  assert.match(waiting,/role="status"/);assert.match(waiting,/prefers-reduced-motion/);assert.doesNotMatch(waiting,/<script/);
  const selectedLanguage=await (await fetch(ui.url+'/oauth-preparing?lang=zh-CN',{headers:{'Accept-Language':'en'}})).text();
  assert.match(selectedLanguage,/正在准备登录授权/);
  const dark=await (await fetch(ui.url+'/oauth-preparing',{headers:{Cookie:'namo_ui_theme=dark'}})).text();assert.match(dark,/data-theme="dark"/);
  const automatic=await (await fetch(ui.url+'/oauth-preparing',{headers:{Cookie:'namo_ui_theme=invalid'}})).text();assert.match(automatic,/data-theme="auto"/);
  const response=await fetch(ui.url+'/oauth-complete?status=success',{headers});const html=await response.text();
  assert.match(html,language==='en'?/Authorization complete/:/授权完成/);
  const nonce=/style nonce="([^"]+)"/.exec(html)?.[1];assert.ok(nonce);assert.ok(response.headers.get('content-security-policy')?.includes(`'nonce-${nonce}'`));
  assert.equal(response.headers.get('referrer-policy'),'no-referrer');
  const failed=await (await fetch(ui.url+'/oauth-complete?status=failed&reason=mcp_oauth_scope',{headers})).text();
  assert.match(failed,language==='en'?/outside the requested scope/:/超出请求范围/);
  const untrusted=await (await fetch(ui.url+'/oauth-complete?reason=%3Cscript%3Ealert(1)%3C%2Fscript%3E',{headers})).text();
  assert.doesNotMatch(untrusted,/<script>|alert\(1\)/);
  const prototype=await (await fetch(ui.url+'/oauth-complete?reason=constructor',{headers})).text();assert.doesNotMatch(prototype,/function Object/);
 }
});

function terminalScript(selections:string[],texts:string[]=[],confirmations:boolean[]=[true]) {
 const messages:string[]=[];
 return {messages,select:async()=>{const v=selections.shift();assert.notEqual(v,undefined,'missing selection');if(v==='$escape')throw new Back();return v!;},text:async(_label:string,_initial?:string,secret?:boolean)=>{const v=texts.shift();assert.notEqual(v,undefined,'missing text');if(secret)assert.ok(!messages.includes(v!));return v!;},confirm:async()=>confirmations.shift()??true,info:(value:string)=>messages.push(value),close:()=>{}};
}
test('terminal execution form updates only edited fields and preserves legacy concurrency and secrets',async t=>{
 const {editExecution}=await import('../src/terminal-settings.js');const f=fixture(t);
 const ui=terminalScript(['bin','$save'],['custom-codex']);assert.equal(await editExecution(f.manager,ui,f.manager.config()),true);
 const raw=JSON.parse(readFileSync(f.file,'utf8'));assert.equal(raw.codex.bin,'custom-codex');assert.equal(raw.concurrency,1);assert.equal(raw.feishu.appSecret,f.raw.feishu.appSecret);assert.deepEqual(raw.custom,f.raw.custom);
});
test('terminal drafts survive validation errors and discard without writing',async t=>{
 const {editExecution}=await import('../src/terminal-settings.js');const f=fixture(t);const before=readFileSync(f.file,'utf8');
 const ui=terminalScript(['concurrency','$save','concurrency','$back'],['70','9']);
 assert.equal(await editExecution(f.manager,ui,f.manager.config()),false);assert.equal(readFileSync(f.file,'utf8'),before);assert.ok(ui.messages.some(s=>s.includes('64')));
});
test('terminal assistant and profile settings use existing versioned management APIs',async t=>{
 const {editAssistant,editExecution,editProfiles}=await import('../src/terminal-settings.js');const f=fixture(t);
 const assistant=terminalScript(['name','$save'],['Compass']);assert.equal(await editAssistant(f.manager,assistant),true);assert.equal(f.manager.state().assistant.values.name,'Compass');
 const profile=terminalScript(['alice','name','$save'],['Sailor']);assert.equal(await editProfiles(f.manager,profile),true);assert.equal(f.manager.profiles().entries[0].name,'Sailor');
 const model=terminalScript(['model','$save'],['sample-model']);assert.equal(await editExecution(f.manager,model,f.manager.config()),true);assert.equal(f.manager.config().agentConnections.profiles[0].model,'sample-model');
});
test('terminal Feishu form keeps existing secret when editing message settings',async t=>{
 const {editFeishu}=await import('../src/terminal-settings.js');const f=fixture(t);
 const ui=terminalScript(['progressIntervalMs','$save'],['10000']);assert.equal(await editFeishu(f.manager,ui,f.manager.config()),true);
 const raw=JSON.parse(readFileSync(f.file,'utf8'));assert.equal(raw.feishu.progressIntervalMs,10000);assert.equal(raw.feishu.appSecret,f.raw.feishu.appSecret);assert.ok(ui.messages.every(s=>!s.includes(f.raw.feishu.appSecret)));
});
test('terminal MCP edit retains credentials and rejects moving them to a different endpoint',async t=>{
 const {manageMcp}=await import('../src/terminal-mcp.js');const f=fixture(t);const revision=f.manager.config().revision;
 f.manager.save(revision,{mcpConnections:[{id:'demo',type:'remote',url:'https://mcp.example/mcp',newToken:'synthetic-private-token'}]});const before=readFileSync(f.file,'utf8');
 const ui=terminalScript(['demo','url','$save','$back','$escape'],['https://other.example/mcp']);
 await assert.rejects(manageMcp(f.manager,ui),Back);assert.equal(readFileSync(f.file,'utf8'),before);assert.ok(ui.messages.some(s=>s.includes('mcp_credential_target_changed')));assert.ok(ui.messages.every(s=>!s.includes('synthetic-private-token')));
});

test('terminal organization access changes preserve existing members and chat restrictions',async t=>{
 const {editAccess}=await import('../src/terminal-settings.js');const f=fixture(t);
 const ui=terminalScript(['mode','organization','tenantKey','$save'],['tenant-example']);
 assert.equal(await editAccess(f.manager,ui,f.manager.config()),true);const value=JSON.parse(readFileSync(f.file,'utf8')).feishu;
 assert.deepEqual(value.access,{mode:'organization',tenantKey:'tenant-example'});assert.deepEqual(value.allowedUserIds,['alice']);assert.deepEqual(value.allowedChatIds,[]);
});
test('terminal MCP add and remove preserve other connections and never display token',async t=>{
 const {manageMcp}=await import('../src/terminal-mcp.js');const f=fixture(t);
 f.manager.save(f.manager.config().revision,{mcpConnections:[{id:'old',type:'remote',url:'https://old.example/mcp',newToken:'old-private'}]});
 const add=terminalScript(['$add','id','url','method','token','token','$save'],['new','https://new.example/mcp','new-private']);
 await manageMcp(f.manager,add);let config=JSON.parse(readFileSync(f.file,'utf8'));assert.equal(config.mcpConnections.length,2);assert.equal(config.mcpConnections.find((v:{id:string})=>v.id==='old').token,'old-private');assert.ok(add.messages.every(s=>!s.includes('new-private')));
 const remove=terminalScript([selectedAction('remove','new')]);await manageMcp(f.manager,remove);config=JSON.parse(readFileSync(f.file,'utf8'));assert.deepEqual(config.mcpConnections.map((v:{id:string})=>v.id),['old']);assert.equal(config.mcpConnections[0].token,'old-private');
});

test('terminal stale configuration rejects save and leaves both draft and external change intact',async t=>{
 const {editExecution}=await import('../src/terminal-settings.js');const f=fixture(t);const rev=f.manager.config().revision;
 const ui=terminalScript(['model','$save','$back'],['terminal-draft']);const originalText=ui.text;
 ui.text=async(label,initial,secret)=>{const answer=await originalText(label,initial,secret);f.manager.save(rev,{concurrency:12});return answer;};
 assert.equal(await editExecution(f.manager,ui,{...f.manager.config(),revision:rev}),false);
 const raw=JSON.parse(readFileSync(f.file,'utf8'));assert.equal(raw.concurrency,12);assert.equal(raw.codex.model,undefined);assert.ok(ui.messages.length>0);
});
test('terminal assistant personality supports escaped newlines',async t=>{
 const {editAssistant}=await import('../src/terminal-settings.js');const f=fixture(t);
 const ui=terminalScript(['personality','$save'],['Line one\\nLine two']);assert.equal(await editAssistant(f.manager,ui),true);assert.equal(f.manager.state().assistant.values.personality,'Line one\nLine two');
});

test('terminal form keeps draft when save confirmation or authorization is cancelled',async()=>{
 const {editForm}=await import('../src/terminal-forms.js');const {Back}=await import('../src/config-prompts.js');
 const prompts=['value','$save','$save','$save'],notices:string[]=[];let confirmations=0,saves=0;
 const ui={select:async()=>prompts.shift()!,text:async()=> 'draft',confirm:async()=>{if(confirmations++===0)throw new Back();return true;},info:(message:string)=>notices.push(message),close:()=>{}};
 const result=await editForm(ui,'test',{value:'before'},[{key:'value',label:'Value',kind:'text'}],draft=>{saves++;if(saves===1)throw new Back();assert.equal(draft.value,'draft');});
 assert.equal(result,true);assert.equal(saves,2);assert.equal(confirmations,3);
});

test('terminal Codex update settings preserve revision and explicit choice',async()=>{
 const {manageUpdates}=await import('../src/terminal-updates.js');let request:unknown;
 const status={supported:true,currentVersion:'1.0',latestVersion:'1.1',checkedAt:null,automatic:false,state:'idle' as const,updateAvailable:true,managed:false,previousVersion:null,error:null};
 const manager={claudeUpdate:async()=>[],codexUpdate:async(input?:unknown)=>{request=input;return {...status,automatic:!!input};}} as unknown as Management;
 const ui=terminalScript([selectedAction('automatic','codex')],[],[true,true]);await manageUpdates(manager,ui,{revision:'fixture-revision'} as any);
 assert.deepEqual(request,{action:'automatic',configRevision:'fixture-revision',enabled:true});
});

test('terminal version checks skip confirmation and display the completed result for the selected CLI', async () => {
  const { manageUpdates } = await import('../src/terminal-updates.js');
  const view = { revision: 'selected-revision' } as import('../src/ui-contract.js').ConfigView;
  const status = { supported: true, currentVersion: '1.0', latestVersion: null, checkedAt: null, automatic: false,
    state: 'idle' as const, updateAvailable: false, managed: false, previousVersion: null, error: null };
  const claude = { ...status, profileId: null, label: 'Claude Code', updateSupported: true };
  const calls: unknown[] = [];
  const manager = {
    async codexUpdate(input?: unknown, options?: unknown) {
      if (!input) return status;
      calls.push([input, options]);
      return { ...status, latestVersion: '1.1', updateAvailable: true };
    },
    async claudeUpdate(input?: unknown, action?: string) {
      if (!input) return [claude];
      calls.push([input, action]);
      return [{ ...claude, latestVersion: '1.0' }];
    },
  } as unknown as Management;
  for (const [selections, version] of [
    [[selectedAction('check', 'codex')], '1.1'],
    [['codex', 'check'], '1.1'],
    [[selectedAction('check', 'claude:')], '1.0'],
    [['claude:', 'check'], '1.0'],
  ] as const) {
    const ui = { ...terminalScript([...selections]), async confirm(): Promise<boolean> { assert.fail('check asked for confirmation'); } };
    const result = await manageUpdates(manager, ui, view);
    assert.ok(result.includes(`最新：${version}`) || result.includes(`latest: ${version}`));
    assert.match(result, version === '1.1' ? /有可用更新|Update available/ : /已是最新版本|Up to date/);
    assert.ok(ui.messages.some(message => /正在检查更新|Checking for updates/.test(message)));
  }
  const codexCall = [{ configRevision: view.revision, action: 'check' }, { waitForCheck: true }];
  const claudeCall = [{ configRevision: view.revision, profileId: null }, 'check'];
  assert.deepEqual(calls, [codexCall, codexCall, claudeCall, claudeCall]);
});

test('terminal CLI update menus return one level at a time and restore the selected item', async () => {
  const { manageUpdates } = await import('../src/terminal-updates.js');
  const view = { revision: 'selected-revision' } as import('../src/ui-contract.js').ConfigView;
  const status = { supported: true, currentVersion: '1.0', latestVersion: '1.1', checkedAt: 1, automatic: false,
    state: 'idle' as const, updateAvailable: true, managed: false, previousVersion: null, error: null };
  const manager = {
    async codexUpdate(input?: unknown) { assert.equal(input, undefined); return status; },
    async claudeUpdate(input?: unknown) {
      assert.equal(input, undefined);
      return [{ ...status, profileId: null, label: 'Claude Code', updateSupported: true }];
    },
  } as unknown as Management;
  const script = terminalScript([selectedAction('automatic', 'codex'), 'claude:', 'automatic', '$escape', '$escape']);
  const focus: (string | undefined)[] = [], preferences: (boolean | undefined)[] = [];
  const ui = {
    ...script,
    async select(_label: string, _options: import('../src/config-prompts.js').Option[], initial?: string) {
      focus.push(initial);
      return script.select();
    },
    async confirm(_label: string, initial?: boolean) {
      preferences.push(initial);
      if (preferences.length === 2) return true;
      throw new Back();
    },
  };
  await assert.rejects(manageUpdates(manager, ui, view), Back);
  assert.deepEqual(focus, [undefined, 'codex', undefined, 'automatic', 'claude:']);
  assert.deepEqual(preferences, [false, false, undefined, true]);

  const home = { ...terminalScript([selectedAction('automatic', 'codex')]), async confirm(): Promise<boolean> { throw new Home(); } };
  await assert.rejects(manageUpdates(manager, home, view), Home);
});

test('terminal config enables Claude, edits its isolated model and selects the default executor independently', async t => {
  const { terminalConfig } = await import('../src/terminal-config.js');
  const f = fixture(t);
  const ui = terminalScript([
    '6', 'claude', 'enabled', '$save',
    '1', 'claude', 'model', 'bin', 'timeoutMs', '$save',
    '1', '$default', 'defaultAgentProfile', 'claude', '$save', '$escape',
  ], ['terminal-model', 'custom-claude', '90000']);
  await terminalConfig(f.manager, ui);
  const { defaultProfile, profiles } = f.manager.config().agentConnections;
  assert.equal(defaultProfile, 'claude');
  assert.deepEqual(profiles.map((p: {id:string;model:string;bin:string;timeoutMs:number}) => [p.id,p.model,p.bin,p.timeoutMs]),
    [['codex','','codex',600000], ['claude','terminal-model','custom-claude',90000]]);
  await terminalConfig(f.manager, terminalScript(['6','claude','settings','enabled','$save','$escape'], [], [false,true]));
  assert.equal(f.manager.config().agentConnections.defaultProfile, 'codex');
});

test('terminal Claude gateway edits mask credentials and require a replacement when changing the endpoint', async t => {
  const { manageAgentConnections } = await import('../src/terminal-agents.js');
  const f = fixture(t), secret = 'fixture-claude-credential';
  const open = (ui: ReturnType<typeof terminalScript>) => manageAgentConnections(f.manager, ui, f.manager.config());
  const ui = terminalScript(['claude','enabled','auth','api-key','baseUrl','newSecret','$save'], ['https://one.example',secret]);
  const input = ui.text;
  ui.text = async (label,initial,hidden) => {
    const result = await input(label,initial,hidden);
    if (result === secret) { assert.equal(hidden,true); assert.equal(initial,''); }
    return result;
  };
  await open(ui);
  const source = () => JSON.parse(readFileSync(f.file,'utf8')).agents.profiles.claude;
  assert.equal(source().gateway.secret,secret);
  assert.equal(source().gateway.auth,'api-key');
  const move = terminalScript(['claude','settings','baseUrl','$save','$back'], ['https://two.example']);
  await open(move);
  assert.equal(source().gateway.baseUrl, 'https://one.example');
  assert.ok([...ui.messages,...move.messages].every(line => !line.includes(secret)));
  await open(terminalScript(['claude','settings','auth','login','$save']));
  assert.equal(source().gateway,undefined);
});

test('terminal login and diagnostic actions use the selected profile and confirm live inference', async t => {
  const { manageAgentConnections } = await import('../src/terminal-agents.js');
  const calls: unknown[][] = [];
  const f = fixture(t,{diagnose:async (_file:string,live:boolean,id:string) => {
    calls.push([live,id]); return [{id:'agent.binary',status:'ok',message:'fixture result'}];
  }});
  const view = f.manager.save(f.manager.config().revision, {claudeCode:{enabled:true}});
  const open = (ui: ReturnType<typeof terminalScript>) => manageAgentConnections(f.manager, ui, view);
  const normal = terminalScript(['claude','diagnose']);
  assert.match(await open(normal),/fixture result/);
  assert.ok(normal.messages.some(line => line.includes('namo login --profile claude') && line.includes(f.file)));
  assert.ok(normal.messages.every(line => !line.includes('--device-auth')));
  await open(terminalScript(['claude','live'],[],[false]));
  assert.deepEqual(calls,[[false,'claude']]);
  await open(terminalScript(['claude','live'],[],[true]));
  const codex = terminalScript(['codex','diagnose']);
  await open(codex);
  assert.ok(codex.messages.some(line => line.includes('namo login --profile codex') && line.includes('--device-auth')));
  assert.deepEqual(calls,[[false,'claude'],[true,'claude'],[false,'codex']]);
});

test('terminal CLI updates offer actions by installation and use the selected Claude target and revision', async () => {
  const { manageUpdates } = await import('../src/terminal-updates.js');
  const view = {revision:'selected-revision'} as import('../src/ui-contract.js').ConfigView;
  const host = {label:'Claude Code', profileId:null, currentVersion:'2.1.330', latestVersion:'2.1.331', automatic:false,
    state:'idle' as const, updateSupported:true, updateAvailable:true, checkedAt:1};
  const statuses = [host, {...host,profileId:'external',updateSupported:false}, {...host,profileId:'missing',currentVersion:null,
    updateSupported:false,automatic:true}];
  const calls: unknown[] = [];
  const manager = {
    codexUpdate: async () => { throw new Error('synthetic-private-diagnostic'); },
    claudeUpdate: async (input?:unknown,action?:string) => { if(input) calls.push([input,action]); return statuses; },
  } as unknown as Management;
  const inspect = {
    ...terminalScript([]), select: async (_title:string,options:import('../src/config-prompts.js').Option[]) => {
      assert.deepEqual(options.filter(item=>!item.action).map(item=>[item.value,item.availableActions]), [
        ['claude:', ['check','automatic','upgrade']], ['claude:external', []], ['claude:missing', ['automatic']],
      ]);
      assert.ok(!options.some(item => item.value==='rollback'));
      return 'claude:external';
    },
  };
  assert.match(await manageUpdates(manager,inspect,view),/安装|installer/);
  assert.ok(inspect.messages.every(line => !line.includes('synthetic-private-diagnostic')));
  await manageUpdates(manager,terminalScript(['claude:','upgrade'],[],[false]),view);
  assert.deepEqual(calls,[]);
  for (const action of ['check','automatic','upgrade']) {
    await manageUpdates(manager,terminalScript([selectedAction(action,'claude:')]),view);
  }
  await manageUpdates(manager,terminalScript([selectedAction('automatic','claude:missing')],[],[false,true]),view);
  assert.deepEqual(calls,[
    [{configRevision:view.revision,profileId:null}, 'check'],
    [{configRevision:view.revision,profileId:null,enabled:true}, 'automatic'],
    [{configRevision:view.revision,profileId:null}, 'upgrade'],
    [{configRevision:view.revision,profileId:'missing',enabled:false}, 'automatic'],
  ]);
});

test('terminal GitHub settings explicitly clear a token without exposing it',async t=>{
 const {editGitHub}=await import('../src/terminal-settings.js');const f=fixture(t);
 f.manager.save(f.manager.config().revision,{github:{source:'token',mode:'shared',repositories:[],allowedUserIds:[]},newGithubToken:'synthetic-github-secret'});
 const ui=terminalScript(['clear','$save'],[],[true,true]);assert.equal(await editGitHub(f.manager,ui,f.manager.config()),true);
 const raw=JSON.parse(readFileSync(f.file,'utf8'));assert.equal(raw.github.token,undefined);assert.ok(ui.messages.every(s=>!s.includes('synthetic-github-secret')));
});


test('workbench schedule controls enforce transitions, stale state, and current access',t=>{
 const f=fixture(t),s=new Store(join(f.data,'bot.sqlite'));
 const source:Incoming={key:'schedule-origin',messageId:'schedule-origin',chatKey:'chat',chatId:'chat',senderId:'alice',text:'/schedule add task daily 2099-01-01T09:00+08:00 work',envelope:{version:1,type:'text',kind:'instruction',chatType:'p2p',scopeKey:'chat',materials:[],limitations:[]}};
 s.enqueue(source);const cwd=chatWorkspace(f.data,'chat:user:alice');mkdirSync(cwd,{recursive:true});
 const reply=new Schedules(s).command(source,()=>({cwd,policyHash:'old'}))!,id=/S-[A-F0-9]{12}/.exec(reply)![0];
 const nextAt=Number(s.db.prepare('SELECT nextAt FROM schedules WHERE id=?').get(id)?.nextAt);
 assert.deepEqual(f.manager.scheduleAction({id,action:'pause',state:'active',nextAt}),{ok:true});
 assert.throws(()=>f.manager.scheduleAction({id,action:'pause',state:'active',nextAt}),/changed|变化/i);
 assert.equal(s.db.prepare('SELECT state FROM schedules WHERE id=?').get(id)?.state,'paused');
 const changed={...f.raw,feishu:{...f.raw.feishu,allowedUserIds:[]}};writeFileSync(f.file,JSON.stringify(changed));
 assert.throws(()=>f.manager.scheduleAction({id,action:'resume',state:'paused',nextAt}),/unavailable|不可用/i);
 assert.equal(s.db.prepare('SELECT state FROM schedules WHERE id=?').get(id)?.state,'paused');
 writeFileSync(f.file,JSON.stringify(f.raw));
 assert.deepEqual(f.manager.scheduleAction({id,action:'resume',state:'paused',nextAt}),{ok:true});
 assert.throws(()=>f.manager.scheduleAction({id,action:'delete',state:'active',nextAt}),/不支持|not available/i);
 f.manager.scheduleAction({id,action:'pause',state:'active',nextAt});
 assert.deepEqual(f.manager.scheduleAction({id,action:'delete',state:'paused',nextAt}),{ok:true});
 assert.equal(s.db.prepare('SELECT state FROM schedules WHERE id=?').get(id)?.state,'deleted');s.close();
});

test('workbench deletes completed schedules and protects the schedule action endpoint',async t=>{
 const f=fixture(t),s=new Store(join(f.data,'bot.sqlite'));
 s.enqueue({key:'schedule-source',messageId:'s',chatKey:'chat',chatId:'chat',senderId:'alice',text:'reminder'});
 s.db.prepare('INSERT INTO schedules VALUES(?,?,?,?,?,?,?,?,?,?,?,?)').run('S-AAAAAAAAAAAA','alice','chat','chat','schedule-source','reminder','old',null,1000,'completed',null,1);s.close();
 const ui=await startUi(f.manager);t.after(()=>ui.close());const post=(cookie='',origin=ui.url)=>fetch(ui.url+'/api/schedules/action',{method:'POST',headers:{'Content-Type':'application/json',Origin:origin,...(cookie?{Cookie:cookie}:{})},body:JSON.stringify({id:'S-AAAAAAAAAAAA',action:'delete',state:'completed',nextAt:1000})});
 assert.equal((await post()).status,401);
 const login=await fetch(ui.url+'/api/session',{method:'POST',headers:{'Content-Type':'application/json',Origin:ui.url},body:JSON.stringify({code:ui.entryUrl.split('#')[1]})});const cookie=login.headers.get('set-cookie')!;
 assert.equal((await post(cookie,'https://attacker.invalid')).status,403);assert.equal((await post(cookie)).status,200);
 const after=new Store(join(f.data,'bot.sqlite'),true);assert.equal(after.db.prepare('SELECT state FROM schedules WHERE id=?').get('S-AAAAAAAAAAAA')?.state,'deleted');after.close();
});
