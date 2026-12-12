import { test } from 'node:test';
import assert from 'node:assert/strict';
import { mkdtempSync, mkdirSync, realpathSync, writeFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { CodexRuntime, RuntimeError } from '../src/runtime.js';
import { classifyControl } from '../src/control-classifier.js';
import type { EvidenceItem } from '../src/ui-contract.js';
import type { PublicProgressEvent } from '../src/public-progress.js';
import { storeFixture } from './helpers.js';
import { Tasks } from '../src/tasks.js';
import { awaitMcpApproval, mcpApprovalCommand } from '../src/mcp-write-approval.js';

const FAKE = `#!/usr/bin/env node
import { createInterface } from 'node:readline';
const write = m => process.stdout.write(JSON.stringify(m)+'\\n');
let directoryMode=false,waitAfterLate=false,apiRegistered=false,pushRegistered=false,mcpRegistered=false,scheduleRegistered=false,controlRegistered=false,planRegistered=false,hostMode=false,apiDescription='',pushDescription='',threadModel,modelInstructions,parallelMode='',parallelReplies=[];
createInterface({input:process.stdin}).on('line', line=>{
 const m=JSON.parse(line);
 if([101,102,103].includes(m.id)&&!m.method){
  parallelReplies.push(m);
  if(parallelMode==='parallel-tools-early'||parallelReplies.length===3)return write({method:'turn/completed',params:{threadId:'thread-one',turn:{id:'turn-one',status:'completed',items:[{id:'final',type:'agentMessage',phase:'final_answer',text:parallelReplies.every(r=>r.result?.success===true)?'parallel tools completed':'tool rejected'}]}}});
  return;
 }
 if(m.id===99&&!m.method){
  if(directoryMode)return;
  const output=m.result?.success===true?'review received':JSON.stringify(m.result??m.error);
  return write({method:'turn/completed',params:{threadId:'thread-one',turn:{id:'turn-one',status:'completed',items:[{id:'final',type:'agentMessage',phase:'final_answer',text:output}]}}});
 }
 if(m.id===98&&!m.method){
  const output=m.result?.success===true?'plan recorded':m.error?.message;
  return write({method:'turn/completed',params:{threadId:'thread-one',turn:{id:'turn-one',status:'completed',items:[{id:'final',type:'agentMessage',phase:'final_answer',text:output}]}}});
 }
 if(!m.method || m.id===undefined)return;
 if(m.method==='initialize')return write({id:m.id,result:{}});
 if(m.method==='config/read')return write({id:m.id,result:{config:m.params.cwd.endsWith('/model-configured')?{model:'configured-model'}:{}}});
 if(m.method==='plugin/list')return write({id:m.id,result:{marketplaces:[]}});
 if(m.method==='skills/list')return write({id:m.id,result:{data:[{cwd:m.params.cwds[0],skills:[],errors:[]}]}});
 if(m.method==='model/list')return write({id:m.id,result:{data:[{model:'default-model',isDefault:true}],nextCursor:null}});
 if(m.method==='thread/start' && new Set((m.params.dynamicTools??[]).map(t=>Object.hasOwn(t,'type')?'canonical':'legacy')).size>1)return write({id:m.id,error:{code:-32600,message:'mixed dynamic tool formats'}});
 if(m.method==='thread/start'){hostMode=m.params.sandbox==='danger-full-access';apiRegistered=(m.params.dynamicTools??[]).some(t=>t.name==='github_api');pushRegistered=(m.params.dynamicTools??[]).some(t=>t.name==='git_push');apiDescription=(m.params.dynamicTools??[]).find(t=>t.name==='github_api')?.description??'';pushDescription=(m.params.dynamicTools??[]).find(t=>t.name==='git_push')?.description??'';mcpRegistered=(m.params.dynamicTools??[]).some(t=>t.name==='mcp_read');scheduleRegistered=(m.params.dynamicTools??[]).some(t=>t.name==='manage_schedule');controlRegistered=(m.params.dynamicTools??[]).some(t=>t.name==='manage_namo');}
 if(m.method==='thread/start')planRegistered=(m.params.dynamicTools??[]).some(t=>t.name==='report_task_plan');
 if(m.method==='thread/start'||m.method==='thread/resume'){threadModel=m.params.model;modelInstructions=m.params.developerInstructions;return write({id:m.id,result:{thread:{id:m.params.threadId||'thread-one'}}});}
 if(m.method==='turn/interrupt'&&directoryMode){write({id:m.id,result:{}});return write({method:'turn/completed',params:{threadId:'thread-one',turn:{id:'turn-one',status:'interrupted',items:[]}}});}
 if(m.method==='turn/interrupt'&&waitAfterLate){
  write({id:m.id,result:{}});
  write({method:'item/started',params:{threadId:m.params.threadId,turnId:'turn-one',item:{id:'cmd',type:'commandExecution',command:'pnpm test',status:'inProgress'}}});
  return write({method:'turn/completed',params:{threadId:m.params.threadId,turn:{id:'turn-one',status:'interrupted',items:[{id:'wait-call',type:'dynamicToolCall',namespace:null,tool:'wait_for_user',status:'completed',success:true}]}}});
 }
 if(m.method==='turn/steer'){
  if(m.params.expectedTurnId!=='turn-one')return write({id:m.id,error:{code:-32602,message:'wrong turn'}});
  if(m.params.input[0].text==='reject')return write({id:m.id,error:{code:-32600,message:'rejected'}});
  write({id:m.id,result:{turnId:'turn-one'}});
  return write({method:'turn/completed',params:{threadId:m.params.threadId,turn:{id:'turn-one',status:'completed',items:[{id:'final',type:'agentMessage',phase:'final_answer',text:'steered answer'}]}}});
 }
 if(m.method==='turn/start'){
  if(m.params.sandboxPolicy || (!hostMode && m.params.permissions!=='feishu-bot') || (hostMode && m.params.permissions!==undefined))return write({id:m.id,error:{code:-32600,message:'legacy permissions rejected'}});
  const prompt=m.params.input[0].text;
  if(prompt==='host-git-policy'||prompt==='sandbox-git-policy'){
   const valid=prompt==='host-git-policy'
    ?hostMode&&modelInstructions.includes('用户指定 CLI 命令时实际执行该命令')&&!modelInstructions.includes('GitHub 使用 github_api')&&!modelInstructions.includes('不要在 Bash 中执行 git push')&&apiDescription.includes('system git and gh CLI')&&pushDescription.includes('system git push')
    :!hostMode&&modelInstructions.includes('GitHub 使用 github_api')&&modelInstructions.includes('不要在 Bash 中执行 git push')&&apiDescription.includes('Use the connected GitHub account')&&pushDescription.includes('Use this host tool whenever');
   write({method:'turn/completed',params:{threadId:'thread-one',turn:{id:'turn-one',status:'completed',items:[{id:'final',type:'agentMessage',phase:'final_answer',text:valid?'policy correct':'policy mismatch'}]}}});
   return write({id:m.id,result:{turn:{id:'turn-one'}}});
  }
  if(prompt.startsWith('{') && JSON.parse(prompt).text==='classifier-test'){
   if(!process.argv.includes('features.shell_tool=false')||!process.argv.includes('web_search="disabled"')||!m.params.outputSchema || Object.keys(m.params.outputSchema.properties).some(k=>!m.params.outputSchema.required.includes(k)))return write({id:m.id,error:{code:-32602,message:'classifier isolation or schema missing'}});
   write({method:'turn/completed',params:{threadId:'thread-one',turn:{id:'turn-one',status:'completed',items:[{id:'final',type:'agentMessage',phase:'final_answer',text:JSON.stringify({kind:'control',operation:'cancel',id:null,value:null,field:null,scope:null,path:null,action:null,stamp:null,note:null,version:null,confirm_duplicate:null})}]}}});
   return write({id:m.id,result:{turn:{id:'turn-one'}}});
  }
  if(prompt.startsWith('{') && JSON.parse(prompt).text==='classifier-fail'){
   write({method:'turn/completed',params:{threadId:'thread-one',turn:{id:'turn-one',status:'failed',error:{message:'invalid schema PRIVATE_DETAILS'},items:[]}}});
   return write({id:m.id,result:{turn:{id:'turn-one'}}});
  }
  if(prompt==='check-model' && (threadModel!=='chosen-model'||m.params.model!=='chosen-model'))return write({id:m.id,error:{code:-32602,message:'model mismatch'}});
  if(prompt==='check-default' && (threadModel!=='default-model'||m.params.model!=='default-model'))return write({id:m.id,error:{code:-32602,message:'default mismatch'}});
  if(['check-model','check-default','check-configured'].includes(prompt) && !modelInstructions.includes('本次任务模型（Namo 为本轮主线程选定）：'+threadModel))
   return write({id:m.id,error:{code:-32602,message:'task model missing from developer instructions'}});
  if(prompt==='check-configured' && (threadModel!=='configured-model'||m.params.model!=='configured-model'))return write({id:m.id,error:{code:-32602,message:'configured default mismatch'}});
  if(prompt==='image-input' && (m.params.input.length!==2 || m.params.input[1].type!=='localImage' || !m.params.input[1].path.endsWith('/accepted.png')))
   return write({id:m.id,error:{code:-32602,message:'image input missing'}});
  if(prompt==='parallel-tools'||prompt==='parallel-tools-early'){
   parallelMode=prompt;write({id:m.id,result:{turn:{id:'turn-one'}}});
   for(const [id,tool] of [[101,'mcp_read'],[102,'github_api'],[103,'read_pull_request']])write({id,method:'item/tool/call',params:{namespace:null,tool,threadId:'thread-one',turnId:'turn-one',callId:'parallel-'+id,arguments:{}}});
   return;
  }
  if(prompt==='directory-request'){
   directoryMode=true;write({id:99,method:'item/tool/call',params:{namespace:null,tool:'manage_namo',threadId:'thread-one',turnId:'turn-one',callId:'directory-call',arguments:{operation:'request_directory',path:'/tmp/project',value:'remaining'}}});
   return write({id:m.id,result:{turn:{id:'turn-one'}}});
  }
  if(prompt==='control'){
   if(!controlRegistered)return write({id:m.id,error:{code:-32602,message:'control not registered'}});
   write({id:99,method:'item/tool/call',params:{namespace:null,tool:'manage_namo',threadId:'thread-one',turnId:'turn-one',callId:'control-call',arguments:{operation:'tasks'}}});
   return write({id:m.id,result:{turn:{id:'turn-one'}}});
  }
  if(prompt==='schedule'){
   if(!scheduleRegistered)return write({id:m.id,error:{code:-32602,message:'schedule not registered'}});
   write({id:99,method:'item/tool/call',params:{namespace:null,tool:'manage_schedule',threadId:'thread-one',turnId:'turn-one',callId:'schedule-call',arguments:{operation:'list'}}});
   return write({id:m.id,result:{turn:{id:'turn-one'}}});
  }
  if(prompt==='mcp'||prompt==='mcp-invalid'){
   if(!mcpRegistered)return write({id:m.id,error:{code:-32602,message:'MCP not registered'}});
   write({id:99,method:'item/tool/call',params:{namespace:null,tool:'mcp_read',threadId:'thread-one',turnId:prompt==='mcp-invalid'?'foreign-turn':'turn-one',callId:'mcp-call',arguments:{connection:'linear',operation:'list'}}});
   return write({id:m.id,result:{turn:{id:'turn-one'}}});
  }
  if(prompt==='github-api'||prompt==='github-api-invalid'){
   if(!apiRegistered)return write({id:m.id,error:{code:-32602,message:'github API not registered'}});
   write({id:99,method:'item/tool/call',params:{namespace:null,tool:'github_api',threadId:'thread-one',turnId:prompt==='github-api-invalid'?'foreign-turn':'turn-one',callId:'api-call',arguments:{requestId:'owner-write',method:'POST',endpoint:'/repos/org/repo/issues',body:{title:'requested'}}}});
   return write({id:m.id,result:{turn:{id:'turn-one'}}});
  }
  if(prompt==='git-push'||prompt==='git-push-invalid'){
   if(!pushRegistered)return write({id:m.id,error:{code:-32602,message:'git push not registered'}});
   write({id:99,method:'item/tool/call',params:{namespace:null,tool:'git_push',threadId:'thread-one',turnId:prompt==='git-push-invalid'?'foreign-turn':'turn-one',callId:'push-call',arguments:{requestId:'publish',directory:'/example',branch:'main',expectedHead:'b'.repeat(40),expectedRemote:'a'.repeat(40)}}});
   return write({id:m.id,result:{turn:{id:'turn-one'}}});
  }
  if(prompt==='review'||prompt==='review-invalid'){
   write({id:99,method:'item/tool/call',params:{namespace:null,tool:'read_pull_request',threadId:'thread-one',turnId:prompt==='review-invalid'?'foreign-turn':'turn-one',callId:'review-call',arguments:{url:'https://github.com/org/private/pull/3'}}});
   return write({id:m.id,result:{turn:{id:'turn-one'}}});
  }
  if(prompt==='task-plan'||prompt==='foreign-task-plan'){
   if(!planRegistered)return write({id:m.id,error:{code:-32602,message:'plan not registered'}});
   write({id:98,method:'item/tool/call',params:{namespace:null,tool:'report_task_plan',threadId:'thread-one',turnId:prompt==='task-plan'?'turn-one':'foreign-turn',callId:'plan-call',arguments:{steps:[{label:'检查实现',status:'completed'},{label:'运行验证',status:'inProgress'}]}}});
   return write({id:m.id,result:{turn:{id:'turn-one'}}});
  }
  if(prompt==='hang')return write({id:m.id,result:{turn:{id:'turn-one'}}});
  if(prompt==='disconnect')return process.exit(1);
  const threadId=m.params.threadId;
  if(prompt==='generated-image'){
   const item={id:'image-1',type:'imageGeneration',status:'completed',savedPath:process.env.CODEX_HOME+'/generated_images/'+threadId+'/result.png'};
   write({method:'item/completed',params:{threadId,turnId:'old-turn',item:{...item,id:'stale'}}});
   write({method:'item/completed',params:{threadId:'other-thread',turnId:'turn-one',item:{...item,id:'foreign'}}});
   write({method:'item/completed',params:{threadId,turnId:'turn-one',item}});
   write({method:'turn/completed',params:{threadId,turn:{id:'turn-one',status:'completed',items:[item,{id:'final',type:'agentMessage',phase:'final_answer',text:'done'}]}}});
   return write({id:m.id,result:{turn:{id:'turn-one'}}});
  }
  if(prompt==='late-start-wait'){
   waitAfterLate=true;
   const cmd={id:'cmd',type:'commandExecution',command:'pnpm test',status:'inProgress'};
   for(const [method,item] of [['item/started',cmd],['item/completed',{...cmd,status:'completed',exitCode:0}],['item/started',cmd]])
    write({method,params:{threadId,turnId:'turn-one',item}});
   write({id:901,method:'item/tool/call',params:{threadId,turnId:'turn-one',callId:'wait-call',namespace:null,tool:'wait_for_user',arguments:{question:'请选择目标'}}});
   return write({id:m.id,result:{turn:{id:'turn-one'}}});
  }
  if(prompt==='active-snapshot'){
   const items=[{id:'active',type:'commandExecution',command:'pnpm test',status:'inProgress'},
    {id:'unknown',type:'mcpToolCall',status:'futureStatus'},
    {id:'final',type:'agentMessage',phase:'final_answer',text:'answer'}];
   write({method:'turn/completed',params:{threadId,turn:{id:'turn-one',status:'completed',items}}});
   return write({id:m.id,result:{turn:{id:'turn-one'}}});
  }
  if(prompt==='public-progress'){
   const item=(method,value,tid='turn-one',thread=threadId)=>write({method,params:{threadId:thread,turnId:tid,item:value}});
   const plan=(tid,thread=threadId)=>write({method:'turn/plan/updated',params:{threadId:thread,turnId:tid,explanation:'PRIVATE_EXPLANATION',plan:[{step:'检查实现',status:'completed'},{step:'运行验证',status:'inProgress'}]}});
   plan('old-turn'); plan('turn-one','another-thread'); plan('turn-one');
   item('item/completed',{id:'stale',type:'agentMessage',phase:'commentary',text:'PRIVATE_STALE'},'old-turn');
   item('item/completed',{id:'foreign',type:'agentMessage',phase:'commentary',text:'PRIVATE_FOREIGN'},'turn-one','another-thread');
   item('item/agentMessage/delta',{id:'delta',type:'agentMessage',phase:'commentary',text:'PRIVATE_DELTA'});
   item('item/reasoning/summaryTextDelta',{id:'summary',type:'reasoning',text:'PRIVATE_SUMMARY'});
   item('item/reasoning/textDelta',{id:'thought',type:'reasoning',text:'PRIVATE_THOUGHT'});
   item('item/completed',{id:'reason',type:'reasoning',summary:['PRIVATE_REASON'],content:['PRIVATE_CONTENT']});
   item('item/started',{id:'comment',type:'agentMessage',phase:'commentary',text:'PRIVATE_PARTIAL'});
   item('item/completed',{id:'async-comment',type:'agentMessage',phase:'commentary',delivery:'async',text:'PRIVATE_ASYNC'});
   item('item/completed',{id:'comment',type:'agentMessage',phase:'commentary',text:'已检查现有实现，接下来验证修改。'});
   for(const [id,command,exitCode] of [['test','pnpm test --password PRIVATE_ARGUMENT',0],['lint','pnpm lint --token PRIVATE_TOKEN',2]]){
    const cmd={id,type:'commandExecution',command,status:'inProgress',cwd:'/PRIVATE_CWD',aggregatedOutput:'PRIVATE_OUTPUT'};
    item('item/started',cmd); item('item/completed',{...cmd,status:'completed',exitCode});
   }
   item('item/started',{id:'tool',type:'mcpToolCall',server:'PRIVATE_SERVER',tool:'PRIVATE_TOOL',arguments:{token:'PRIVATE_ARGS'},status:'inProgress'});
   item('item/completed',{id:'tool',type:'mcpToolCall',server:'PRIVATE_SERVER',tool:'PRIVATE_TOOL',status:'completed',success:false,result:'PRIVATE_RESULT'});
   item('item/completed',{id:'files',type:'fileChange',status:'completed',changes:[{path:'/PRIVATE_FILE',kind:{type:'update'},diff:'PRIVATE_DIFF'}]});
   write({method:'turn/plan/updated',params:{threadId,turnId:'turn-one',plan:[{step:'检查实现',status:'completed'},{step:'运行验证',status:'completed'}]}});
   write({method:'turn/completed',params:{threadId,turn:{id:'turn-one',status:'completed',items:[{id:'final',type:'agentMessage',phase:'final_answer',text:'answer'}]}}});
   return write({id:m.id,result:{turn:{id:'turn-one'}}});
  }
  if(prompt==='evidence'||prompt==='evidence-fail'){
   const command={id:'cmd',type:'commandExecution',command:'pnpm test --password PRIVATE_ARGUMENT',cwd:process.cwd(),status:'inProgress',aggregatedOutput:'PRIVATE_OUTPUT'};
   write({method:'item/completed',params:{threadId,turnId:'old-turn',item:{...command,id:'stale'}}});
   write({method:'turn/completed',params:{threadId,turn:{id:'old-turn',status:'completed',items:[{id:'old',type:'agentMessage',text:'WRONG_ANSWER'}]}}});
   write({method:'item/started',params:{threadId,turnId:'turn-one',item:command}});
   write({method:'item/completed',params:{threadId:'another-thread',turnId:'turn-one',item:{...command,id:'foreign'}}});
   write({method:'item/completed',params:{threadId,turnId:'turn-one',item:{...command,status:'completed',exitCode:1,durationMs:14}}});
   write({method:'turn/completed',params:{threadId,turn:{id:'turn-one',status:prompt==='evidence-fail'?'failed':'completed',items:[{id:'final',type:'agentMessage',phase:'final_answer',text:'answer'}]}}});
   return write({id:m.id,result:{turn:{id:'turn-one'}}});
  }
  write({method:'item/completed',params:{threadId,turnId:'turn-one',item:{id:'comment',type:'agentMessage',phase:'commentary',text:'private progress'}}});
  const item={id:'final',type:'agentMessage',phase:'final_answer',text:'public answer'};
  write({method:'item/completed',params:{threadId,turnId:'turn-one',item}});
  write({method:'turn/completed',params:{threadId,turn:{id:'turn-one',status:prompt==='fail'?'failed':'completed',items:[]}}});
  return write({id:m.id,result:{turn:{id:'turn-one'}}});
 }
});
`;

function fixture(t: { after: (fn: () => void) => void }, timeoutMs = 1000) {
  const dir = mkdtempSync(join(tmpdir(), 'bot-rpc-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const bin = join(dir, 'codex.mjs'); writeFileSync(bin, FAKE, { mode: 0o700 });
  return { dir, runtime: new CodexRuntime({ bin, home: join(dir, 'home'), timeoutMs, sandbox: 'read-only' }) };
}

test('actual subprocess framing handles completion-before-response and excludes commentary', async t => {
  const { dir, runtime } = fixture(t);
  const threads: string[] = [];
  const result = await runtime.run({ cwd: dir, prompt: 'hello', signal: new AbortController().signal,
    onThread: id => threads.push(id), onTurn: () => {} });
  assert.equal(result.text, 'public answer'); assert.deepEqual(threads, ['thread-one']);
  const resumed = await runtime.run({ cwd: dir, prompt: 'hello', threadId: 'previous-thread', signal: new AbortController().signal,
    onThread: () => {}, onTurn: () => {} });
  assert.equal(resumed.threadId, 'previous-thread');
});

test('current turn image generation is staged once and foreign turn events are ignored', async t => {
  const {dir,runtime}=fixture(t), cwd=realpathSync(dir), root=join(dir,'home','generated_images','thread-one');
  mkdirSync(root,{recursive:true});
  const bytes=Buffer.from([137,80,78,71,13,10,26,10,1,2,3]);writeFileSync(join(root,'result.png'),bytes);
  const result=await runtime.run({cwd,prompt:'generated-image',runId:'run-one',signal:new AbortController().signal,onThread(){},onTurn(){}});
  assert.equal(result.generatedImages?.length,1);assert.equal(result.generatedImageFailures,undefined);
  assert.equal(result.generatedImages![0].size,bytes.length);
});

test('failed turn cannot pass as a successful response even if text was emitted', async t => {
  const { dir, runtime } = fixture(t);
  await assert.rejects(runtime.run({ cwd: dir, prompt: 'fail', signal: new AbortController().signal,
    onThread: () => {}, onTurn: () => {} }), (e: unknown) => e instanceof RuntimeError && e.code === 'turn_failed');
});

test('selected model reaches thread and turn, including default on resumed threads', async t => {
  const {dir,runtime}=fixture(t);
  for(const [model,prompt] of [['chosen-model','check-model'],[null,'check-default']] as const) {
    const result=await runtime.run({cwd:dir,threadId:'thread-one',model,prompt,signal:new AbortController().signal,onThread(){},onTurn(){}});
    assert.equal(result.text,'public answer');
  }
});

test('configured Codex default takes precedence over catalog recommendation and is frozen', async t => {
  const {dir,runtime}=fixture(t), frozen:string[]=[];
  const result=await runtime.run({cwd:join(dir,'model-configured'),model:null,prompt:'check-configured',signal:new AbortController().signal,onThread(){},onTurn(){},onModel:model=>frozen.push(model)});
  assert.equal(result.text,'public answer');assert.deepEqual(frozen,['configured-model']);
});

test('host-accepted images use official localImage input items alongside text',async t=>{
  const {dir,runtime}=fixture(t),path=join(dir,'accepted.png');
  const result=await runtime.run({cwd:dir,prompt:'image-input',images:[{id:'a'.repeat(64),path,sha256:'b'.repeat(64),mime:'image/png',width:1,height:1,bytes:1}],
    signal:new AbortController().signal,onThread(){},onTurn(){}});
  assert.equal(result.text,'public answer');
});

test('owner host Git guidance allows actual CLI while isolated Git guidance keeps host tools', async t => {
  const {dir,runtime}=fixture(t);
  const common={cwd:dir,signal:new AbortController().signal,onThread(){},onTurn(){},
    onGitHub:async()=>({}),onGitPush:async()=>({})};
  const host=await runtime.run({...common,taskId:'owner-task',hostExecution:true,prompt:'host-git-policy'});
  const isolated=await runtime.run({...common,taskId:'member-task',prompt:'sandbox-git-policy'});
  assert.equal(host.text,'policy correct');
  assert.equal(isolated.text,'policy correct');
});

test('stream disconnect fails promptly and hanging turns obey the timeout', async t => {
  const { dir, runtime } = fixture(t, 100);
  await assert.rejects(runtime.run({ cwd: dir, prompt: 'disconnect', signal: new AbortController().signal,
    onThread: () => {}, onTurn: () => {} }), (e: unknown) => e instanceof RuntimeError && e.code === 'runtime_disconnected');
  await assert.rejects(runtime.run({ cwd: dir, prompt: 'hang', signal: new AbortController().signal,
    onThread: () => {}, onTurn: () => {} }), (e: unknown) => e instanceof RuntimeError && e.code === 'turn_timeout');
});

test('cancellation kills the owned subprocess and rejects the turn', async t => {
  const { dir, runtime } = fixture(t);
  const abort = new AbortController();
  await assert.rejects(runtime.run({ cwd: dir, prompt: 'hang', signal: abort.signal,
    onThread: () => {}, onTurn: () => abort.abort() }), (e: unknown) => e instanceof RuntimeError && e.code === 'cancelled');
});

test('running input uses turn/steer with an exact turn receipt and explicit rejection is distinguishable', async t => {
  const { dir, runtime } = fixture(t, 2000); const receipts: string[] = [];
  let steering: Promise<void> | undefined;
  const completed = await runtime.run({ cwd: dir, prompt: 'hang', signal: new AbortController().signal, onThread() {}, onTurn() {},
    onReady(controls) { steering = (async () => {
      receipts.push(await controls.steer('reject'));
      receipts.push(await controls.steer('追加要求'));
    })(); } });
  await steering; assert.deepEqual(receipts, ['rejected', 'accepted']); assert.equal(completed.text, 'steered answer');
});

test('a turn completed before readiness never sends a steer to the next turn', async t => {
  const { dir, runtime } = fixture(t); let receipt: Promise<string> | undefined;
  await runtime.run({ cwd: dir, prompt: 'hello', signal: new AbortController().signal, onThread() {}, onTurn() {},
    onReady(controls) { receipt = controls.steer('late amendment'); } });
  assert.equal(await receipt, 'not_active');
});

test('evidence before turn/start response is scoped to the acknowledged turn and strips output and arguments', async t => {
  const { dir, runtime } = fixture(t), events: EvidenceItem[] = [];
  const result = await runtime.run({ cwd: dir, prompt: 'evidence', signal: new AbortController().signal,
    onThread() {}, onTurn() {}, onEvidence: e => events.push(e) });
  assert.equal(result.text, 'answer'); assert.equal(events.length, 2);
  assert.deepEqual(events.map(e => e.status), ['running', 'completed']);
  assert.equal(events[1].exitCode, 1); assert.equal(events[1].label, 'pnpm test');
  assert.doesNotMatch(JSON.stringify(events), /PRIVATE|stale|foreign|WRONG/);
});

test('failed turns retain observed operations and evidence storage failure stops the owned runtime', async t => {
  const { dir, runtime } = fixture(t), events: EvidenceItem[] = [];
  await assert.rejects(runtime.run({ cwd: dir, prompt: 'evidence-fail', signal: new AbortController().signal,
    onThread() {}, onTurn() {}, onEvidence: e => events.push(e) }),
  (e: unknown) => e instanceof RuntimeError && e.code === 'turn_failed');
  assert.equal(events.length, 2);
  await assert.rejects(runtime.run({ cwd: dir, prompt: 'evidence', signal: new AbortController().signal,
    onThread() {}, onTurn() {}, onEvidence() { throw new Error('PRIVATE_STORAGE_ERROR'); } }),
  (e: unknown) => e instanceof RuntimeError && e.code === 'evidence_storage_error');
});

test('PR review tool handles buffered calls asynchronously and sanitizes errors without exposing credentials',async t=>{
 const{dir,runtime}=fixture(t);let calls=0;
 const run=(prompt:string,onReview:(args:unknown)=>Promise<unknown>)=>runtime.run({cwd:dir,prompt,signal:new AbortController().signal,onThread(){},onTurn(){},onWait(){return 'unused';},onReview});
 const result=await run('review',async args=>{calls++;assert.deepEqual(args,{url:'https://github.com/org/private/pull/3'});await new Promise(r=>setTimeout(r,10));return{headSha:'a'.repeat(40)};});
 assert.equal(result.text,'review received');assert.equal(calls,1);
 const failure=await run('review',async()=>{throw new Error('PRIVATE_TOKEN in upstream error');});
 assert.match(failure.text,/github_review_unavailable/);assert.doesNotMatch(failure.text,/PRIVATE_TOKEN/);
 await run('review-invalid',async()=>{throw new Error('should not run');});
});

test('public progress before start receipt keeps scoped commentary, plan steps and safe tool summaries', async t => {
  const { dir, runtime } = fixture(t), progress: PublicProgressEvent[] = [], phases: string[] = [];
  let bound = false;
  const result = await runtime.run({ cwd: dir, prompt: 'public-progress', signal: new AbortController().signal,
    onThread() {}, onTurn() { bound = true; }, onActivity: phase => phases.push(phase),
    onProgress: event => { assert.equal(bound, true); progress.push(event); } });
  assert.equal(result.text, 'answer'); assert.equal(progress.length, 10);
  assert.ok(progress.every(event => event.threadId === 'thread-one' && event.turnId === 'turn-one'));
  assert.deepEqual(progress.filter(event => event.kind === 'commentary').map(event => event.text), ['已检查现有实现，接下来验证修改。']);
  assert.deepEqual(progress.filter(event => event.kind === 'plan').map(event => [event.status, event.text]), [
    ['running', '计划：已完成 1/2 项，正在处理 1 项'], ['completed', '计划：已完成 2/2 项'],
  ]);
  assert.deepEqual(progress.find(event => event.kind === 'plan')?.steps, [
    { label: '检查实现', status: 'completed' }, { label: '运行验证', status: 'inProgress' },
  ]);
  assert.deepEqual(progress.filter(event => event.id === 'test').map(event => [event.status, event.text]), [
    ['running', 'pnpm test：执行中'], ['completed', 'pnpm test：已结束，退出码 0'],
  ]);
  assert.deepEqual(progress.filter(event => event.id === 'lint').map(event => [event.status, event.text]), [
    ['running', 'pnpm lint：执行中'], ['failed', 'pnpm lint：未成功结束，退出码 2'],
  ]);
  assert.equal(progress.findLast(event => event.id === 'tool')?.status, 'failed');
  assert.equal(progress.find(event => event.id === 'files')?.text, '修改文件：已结束');
  assert.equal(phases[0], 'working'); assert.doesNotMatch(JSON.stringify(progress), /PRIVATE/);
});

test('the task plan tool records steps only for the bound turn', async t => {
  const { dir, runtime } = fixture(t), progress: PublicProgressEvent[] = [];
  const run = (prompt: string) => runtime.run({ cwd:dir, prompt,signal:new AbortController().signal,
    onThread(){},onTurn(){},onProgress:event=>progress.push(event) });
  assert.equal((await run('task-plan')).text,'plan recorded');
  assert.equal((await run('foreign-task-plan')).text,'plan_invalid_call');
  assert.equal(progress.length,1);
  assert.deepEqual(progress[0].plan,{total:2,completed:1,running:1});
  assert.deepEqual(progress[0].steps,[{label:'检查实现',status:'completed'},{label:'运行验证',status:'inProgress'}]);
});

test('late starts cannot reopen a completed operation, regress activity or block a subsequent wait', async t => {
  const { dir, runtime } = fixture(t), progress: PublicProgressEvent[] = [], phases: string[] = [], evidence: EvidenceItem[] = [];
  let waits = 0;
  const result = await runtime.run({ cwd: dir, prompt: 'late-start-wait', signal: new AbortController().signal,
    onThread() {}, onTurn() {}, onActivity: phase => phases.push(phase), onProgress: event => progress.push(event),
    onEvidence: item => evidence.push(item), onWait() { waits++; return 'stored-wait'; } });
  assert.equal(result.waiting?.id, 'stored-wait'); assert.equal(waits, 1);
  assert.deepEqual(progress.map(event => event.status), ['running', 'completed']);
  assert.deepEqual(evidence.map(item => item.status), ['running', 'completed']);
  // The two delayed starts (before and after wait persistence) are both ignored.
  assert.deepEqual(phases, ['command', 'working', 'working']);
});

test('an explicit active or unknown tool status in a terminal snapshot never becomes a completed action', async t => {
  const { dir, runtime } = fixture(t), progress: PublicProgressEvent[] = [];
  const result = await runtime.run({ cwd: dir, prompt: 'active-snapshot', signal: new AbortController().signal,
    onThread() {}, onTurn() {}, onProgress: event => progress.push(event) });
  assert.equal(result.text, 'answer'); assert.equal(progress.length, 1);
  assert.equal(progress[0].id, 'active'); assert.equal(progress[0].status, 'running');
  assert.equal(progress[0].text, 'pnpm test：执行中');
});

 test('GitHub API is registered on new threads and rejects foreign turns without calling the host',async t=>{
 const {dir,runtime}=fixture(t);let calls=0;
 const run=(prompt:string,onGitHub:(args:unknown)=>Promise<unknown>)=>runtime.run({cwd:dir,prompt,signal:new AbortController().signal,onThread(){},onTurn(){},onGitHub});
 assert.equal((await run('github-api',async args=>{calls++;assert.equal((args as any).method,'POST');return {state:'completed'};})).text,'review received');
 await run('github-api-invalid',async()=>{calls++;throw Error('must not run');});assert.equal(calls,1);
 const failure=await run('github-api',async()=>{throw Error('PRIVATE_CREDENTIAL');});assert.match(failure.text,/github_api_unavailable/);assert.doesNotMatch(failure.text,/PRIVATE_CREDENTIAL/);
 });

 test('Git push is registered on Codex threads and keeps host errors private',async t=>{
 const {dir,runtime}=fixture(t);let calls=0;
 const run=(prompt:string,onGitPush:(args:unknown,signal:AbortSignal)=>Promise<unknown>)=>runtime.run({cwd:dir,prompt,signal:new AbortController().signal,onThread(){},onTurn(){},onGitPush});
 assert.equal((await run('git-push',async args=>{calls++;assert.equal((args as {requestId:string}).requestId,'publish');return {state:'completed'};})).text,'review received');
 await run('git-push-invalid',async()=>{calls++;throw Error('must not run');});assert.equal(calls,1);
 const failure=await run('git-push',async()=>{throw Error('PRIVATE_CREDENTIAL');});assert.match(failure.text,/git_push_unavailable/);assert.doesNotMatch(failure.text,/PRIVATE_CREDENTIAL/);
 });

 test('MCP tool is registered on new threads and rejects foreign turns and unsafe errors',async t=>{
 const {dir,runtime}=fixture(t);let calls=0;
 const run=(prompt:string,onMcp:(args:unknown)=>Promise<unknown>)=>runtime.run({cwd:dir,prompt,signal:new AbortController().signal,onThread(){},onTurn(){},onMcp});
 assert.equal((await run('mcp',async args=>{calls++;assert.equal((args as any).connection,'linear');return {data:[]};})).text,'review received');
 await run('mcp-invalid',async()=>{calls++;throw Error('must not run');});assert.equal(calls,1);
 const failure=await run('mcp',async()=>{throw Error('PRIVATE_CREDENTIAL');});assert.match(failure.text,/mcp_connection_failed/);assert.doesNotMatch(failure.text,/PRIVATE_CREDENTIAL/);
 });

test('timed out MCP and GitHub calls cannot outlive the model turn', async t => {
 const {dir,runtime}=fixture(t,100);
 for (const kind of ['mcp','github-api'] as const) {
  let toolSignal:AbortSignal|undefined;
  const pending=async (_args:unknown,signal:AbortSignal)=>{
   toolSignal=signal;
   await new Promise<void>(resolve=>signal.addEventListener('abort',()=>resolve(),{once:true}));
   throw new Error('cancelled');
  };
  await assert.rejects(runtime.run({cwd:dir,prompt:kind,signal:new AbortController().signal,onThread(){},onTurn(){},
   ...(kind==='mcp'?{onMcp:pending}:{onGitHub:pending})}),
   (e:unknown)=>e instanceof RuntimeError&&e.code==='turn_timeout');
  assert.equal(toolSignal?.aborted,true);
 }
});

test('a late approval after a timed out tool call cannot authorize dispatch', async t => {
 const {dir,runtime}=fixture(t,150), {store}=storeFixture(t,'namo-turn-approval-');
 store.enqueue({key:'task',messageId:'task',chatKey:'chat',chatId:'chat',senderId:'alice',text:'request'});
 const task=new Tasks(store).create(store.get('task')!,{cwd:dir,policyHash:'test'});
 store.db.prepare("UPDATE tasks SET state='running' WHERE id=?").run(task.id);
 let dispatched=false;
 await assert.rejects(runtime.run({cwd:dir,prompt:'mcp',signal:new AbortController().signal,onThread(){},onTurn(){},
  onMcp:async (_args,signal)=>{await awaitMcpApproval(store,task,'remote','https://example.com/mcp','write',{},'scope',signal,()=>true);dispatched=true;return {};}}),
  (e:unknown)=>e instanceof RuntimeError&&e.code==='turn_timeout');
 const row=store.db.prepare("SELECT key,value FROM settings WHERE key LIKE 'mcp-approval:%'").get()!;
 assert.equal(JSON.parse(String(row.value)).state,'cancelled');
 const id=String(row.key).slice('mcp-approval:'.length);
 store.enqueue({key:'approve',messageId:'approve',chatKey:'chat',chatId:'chat',senderId:'alice',text:`/mcp-approve ${id} --confirm`});
 mcpApprovalCommand(store,store.get('approve')!);
 assert.match(String(store.db.prepare("SELECT content FROM outbox WHERE inboxKey='approve' AND kind='result'").get()?.content),/不能重复/);
 assert.equal(dispatched,false);
});

test('MCP, GitHub and review calls may overlap without rejecting authorized tools',async t=>{
 const {dir,runtime}=fixture(t,5000),calls:string[]=[];
 const callback=(name:string,delay:number)=>async()=>{calls.push(name);await new Promise(resolve=>setTimeout(resolve,delay));return {ok:true};};
 const result=await runtime.run({cwd:dir,prompt:'parallel-tools',signal:new AbortController().signal,onThread:()=>{},onTurn:()=>{},onMcp:callback('mcp',30),onGitHub:callback('github',60),onReview:callback('review',90)});
 assert.equal(result.text,'parallel tools completed');assert.deepEqual(calls,['mcp','github','review']);
});

test('a turn cannot complete while any overlapping host tool remains active',async t=>{
 const {dir,runtime}=fixture(t,5000);
 const callback=(delay:number)=>async()=>{await new Promise(resolve=>setTimeout(resolve,delay));return {ok:true};};
 await assert.rejects(runtime.run({cwd:dir,prompt:'parallel-tools-early',signal:new AbortController().signal,onThread:()=>{},onTurn:()=>{},onMcp:callback(30),onGitHub:callback(100),onReview:callback(150)}),/github_review_protocol_error/);
});


test('schedule tool is registered and routed to the host', async t=>{
 const {dir,runtime}=fixture(t);let calls=0;
 const result=await runtime.run({cwd:dir,prompt:'schedule',signal:new AbortController().signal,onThread(){},onTurn(){},onSchedule:(args,id)=>{calls++;assert.deepEqual(args,{operation:'list'});assert.equal(id,'schedule-call');return {result:'ok'};}});
 assert.equal(calls,1);assert.equal(result.text,'review received');
});


test('natural management tool is registered and routed to the host', async t=>{
 const {dir,runtime}=fixture(t);let calls=0;
 const result=await runtime.run({cwd:dir,prompt:'control',signal:new AbortController().signal,onThread(){},onTurn(){},onControl:(args,id)=>{calls++;assert.deepEqual(args,{operation:'tasks'});assert.equal(id,'control-call');return {result:[]};}});
 assert.equal(calls,1);assert.equal(result.text,'review received');
});


test('a directory request stops the model turn after the durable approval request',async t=>{
 const {dir,runtime}=fixture(t);
 const result=await runtime.run({cwd:dir,prompt:'directory-request',signal:new AbortController().signal,onThread(){},onTurn(){},onControl:()=>({result:'已发出目录权限确认请求 DIR-AAAAAAAAAAAA；尚未修改白名单。'})});
 assert.match(result.text,/已发出目录权限确认请求/);
});


test('out-of-band classifier uses the official isolated no-tool protocol',async t=>{
 const {dir}=fixture(t);
 const result=await classifyControl({bin:join(dir,'codex.mjs'),home:dir,timeoutMs:1000,sandbox:'read-only'},
  {text:'classifier-test',now:'2030-01-01T00:00:00Z',timezone:'UTC',pending:[{id:'N-AAAAAAAAAAAA',state:'running'}]},new AbortController().signal);
 assert.deepEqual(result,{kind:'control',operation:'cancel'});
});


test('classifier failure keeps only a safe category',async t=>{
 const {dir}=fixture(t);
 await assert.rejects(classifyControl({bin:join(dir,'codex.mjs'),home:dir,timeoutMs:1000,sandbox:'read-only'},
  {text:'classifier-fail',now:'2030-01-01T00:00:00Z',timezone:'UTC',pending:[]},new AbortController().signal),
  (error:unknown)=>error instanceof RuntimeError&&error.code==='control_classification_failed'&&error.detail==='schema');
});
