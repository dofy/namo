import { storeFixture } from './helpers.js';
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync, writeFileSync, realpathSync, mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';

import { join } from 'node:path';
import { Store } from '../src/store.js';
import { Tasks } from '../src/tasks.js';
import { loadConfig, parseConfig } from '../src/config.js';
import { executionPolicy } from '../src/access.js';
import { githubApi, assertGitHubApiDelivery } from '../src/github-api.js';
import { gitPush, GIT_PUSH_TOOL } from '../src/github-push.js';
import { ScopedGitHubAdapter, parseGitHubAccessConfig, publicGitHubAccess } from '../src/github-access.js';
import { Management } from '../src/management.js';

const credential='synthetic-github-account-token';
function fixture(t:any,chatType:'p2p'|'group'='p2p',owner='alice',tenant='tenant'){
  const { dir, store } = storeFixture(t, 'namo-github-simple-');
  const file = join(dir, 'config.json');
  writeFileSync(file,JSON.stringify({dataDir:dir,feishu:{appId:'app',appSecret:'synthetic-feishu',allowedUserIds:['alice'],access:{mode:'organization',tenantKey:'tenant'}},
    codex:{home:join(dir,'auth'),sandbox:'workspace-write',networkAccess:true,allowLocalCommits:true,directories: []},
    github:{mode:'simple',ownerUserId:'alice',token:credential,repositories:[],allowedUserIds:[],...(chatType==='group'?{grants:[{repository:'org/repo',organization:false,userIds:[],chatIds:['chat']}]}:{})}}));
  store.enqueue({key:'input',messageId:'input',chatKey:'app:chat',chatId:'chat',senderId:owner,text:'GitHub task',envelope:{version:1,type:'text',kind:'instruction',scopeKey:'app:chat',chatType,tenantKey:tenant,materials:[],limitations:[]}});
  const task=new Tasks(store).create(store.get('input')!,{cwd:dir,policyHash:'test'});
  new Tasks(store).start(task);
  const edit=(fn:(c:any)=>void)=>{const c=JSON.parse(readFileSync(file,'utf8'));fn(c);writeFileSync(file,JSON.stringify(c));};
  return {dir,file,store,task,edit,call:(args:unknown,fetcher:typeof fetch,signal=new AbortController().signal)=>githubApi(store,file,task,args,signal,{fetch:fetcher})};
}
const get={requestId:'read',method:'GET',endpoint:'/repos/org/repo/pulls?per_page=10'};
const post={requestId:'comment-1',method:'POST',endpoint:'/repos/org/repo/issues/1/comments',body:{body:'requested comment'}};

test('host Git push identifies a remote URL or repository name instead of a commit SHA',async t=>{
 const f=fixture(t),request={requestId:'publish',directory:f.dir,branch:'main',expectedHead:'b'.repeat(40)};
 assert.equal(GIT_PUSH_TOOL.inputSchema.properties.expectedRemote.pattern,'^[0-9a-fA-F]{40}$');
 assert.match(GIT_PUSH_TOOL.inputSchema.properties.expectedRemote.description,/object\.sha/);
 for(const expectedRemote of ['git@github.com:org/repo.git','org/repo','https://github.com/org/repo.git']) {
   await assert.rejects(gitPush(f.store,f.file,f.task,{...request,expectedRemote},new AbortController().signal),/git_push_expected_remote_invalid/);
 }
});

test('host Git push publishes only the checked local commit and verifies the remote ref',async t=>{
 const f=fixture(t),directory=realpathSync(mkdtempSync(join(tmpdir(),'namo-git-push-project-'))),head='b'.repeat(40),before='a'.repeat(40);
 t.after(()=>rmSync(directory,{recursive:true,force:true}));
 f.store.db.prepare('INSERT INTO task_directories(taskId,path) VALUES(?,?)').run(f.task.id,directory);
 f.edit(c=>{c.codex.directories=[directory];});
 let remote=before,tracking='9'.repeat(40),pushes=0;
 const run=async(args:string[],env:NodeJS.ProcessEnv)=>{
   if(args.includes('config'))return 'core.repositoryformatversion\nremote.origin.url';
   if(args.includes('rev-parse'))return args.at(-1)==='HEAD'?head:args.at(-1)==='--show-toplevel'?directory:tracking;
   if(args.includes('symbolic-ref'))return 'main';
   if(args.includes('get-url'))return 'git@github.com:org/repo.git';
   if(args.includes('ls-remote'))return `${remote}\trefs/heads/main`;
   if(args.includes('merge-base')){assert.deepEqual(args.slice(-2),[tracking,head]);return '';}
   if(args.includes('update-ref')){assert.deepEqual(args.slice(-3),['refs/remotes/origin/main',head,tracking]);tracking=head;return '';}
   if(args.includes('push')){
     pushes++;assert.equal(args.at(-1),`${head}:refs/heads/main`);
     assert.equal(env.GIT_CONFIG_KEY_0,'http.https://github.com/.extraheader');
     assert.equal(env.GIT_CONFIG_KEY_1,'core.hooksPath');
     assert.equal(env.GIT_CONFIG_VALUE_1,'/dev/null');
     assert.ok(env.GIT_CONFIG_VALUE_0?.startsWith('AUTHORIZATION: basic '));
     remote=head;return '';
   }
   throw Error('unexpected git call');
 };
 const request={requestId:'publish',directory,branch:'main',expectedHead:head,expectedRemote:before};
 const call=(value:unknown)=>gitPush(f.store,f.file,f.task,value,new AbortController().signal,{run});
 assert.equal((await call(request) as any).trackingUpdated,true);assert.equal(pushes,1);assert.equal(tracking,head);
 assert.equal((await call(request) as any).head,head);assert.equal(pushes,1);
 assert.equal((await call({...request,requestId:'another'}) as any).alreadyPublished,true);assert.equal(pushes,1);
 await assert.rejects(call({...request,requestId:'outside',directory:'/tmp'}),/git_push_directory_denied/);
});

test('host Git push reports a failed local tracking update without losing verified remote success',async t=>{
 const f=fixture(t),directory=realpathSync(mkdtempSync(join(tmpdir(),'namo-git-push-project-'))),head='b'.repeat(40),before='a'.repeat(40);
 t.after(()=>rmSync(directory,{recursive:true,force:true}));
 f.store.db.prepare('INSERT INTO task_directories(taskId,path) VALUES(?,?)').run(f.task.id,directory);
 f.edit(c=>{c.codex.directories=[directory];});
 let remote=before,pushes=0;
 const run=async(args:string[])=>{
   if(args.includes('config'))return 'core.repositoryformatversion\nremote.origin.url';
   if(args.includes('rev-parse'))return args.at(-1)==='HEAD'?head:args.at(-1)==='--show-toplevel'?directory:before;
   if(args.includes('symbolic-ref'))return 'main';
   if(args.includes('get-url'))return 'git@github.com:org/repo.git';
   if(args.includes('ls-remote'))return `${remote}\trefs/heads/main`;
   if(args.includes('merge-base'))return '';
   if(args.includes('update-ref'))throw Error('local reference changed');
   if(args.includes('push')){pushes++;remote=head;return '';}
   throw Error('unexpected git call');
 };
 const result=await gitPush(f.store,f.file,f.task,{requestId:'publish',directory,branch:'main',expectedHead:head,expectedRemote:before},
   new AbortController().signal,{run}) as any;
 assert.equal(result.state,'completed');assert.equal(result.head,head);assert.equal(result.trackingUpdated,false);assert.equal(pushes,1);
});

test('host Git push refuses remote drift before a write',async t=>{
 const f=fixture(t),directory=realpathSync(mkdtempSync(join(tmpdir(),'namo-git-push-project-'))),head='b'.repeat(40),before='a'.repeat(40);
 t.after(()=>rmSync(directory,{recursive:true,force:true}));
 f.store.db.prepare('INSERT INTO task_directories(taskId,path) VALUES(?,?)').run(f.task.id,directory);
 f.edit(c=>{c.codex.directories=[directory];});
 let pushes=0;
 const run=async(args:string[])=>{
   if(args.includes('config'))return 'core.repositoryformatversion\nremote.origin.url';
   if(args.includes('rev-parse'))return args.at(-1)==='HEAD'?head:directory;
   if(args.includes('symbolic-ref'))return 'main';
   if(args.includes('get-url'))return 'git@github.com:org/repo.git';
   if(args.includes('ls-remote'))return `${'c'.repeat(40)}\trefs/heads/main`;
   if(args.includes('push')){pushes++;return '';}
   throw Error('unexpected git call');
 };
 await assert.rejects(gitPush(f.store,f.file,f.task,{requestId:'drift',directory,branch:'main',expectedHead:head,expectedRemote:before},
   new AbortController().signal,{run}),/git_push_remote_changed/);
 assert.equal(pushes,0);
});

test('host Git push rejects repository URL rewrites before loading the credential',async t=>{
 const f=fixture(t),directory=realpathSync(mkdtempSync(join(tmpdir(),'namo-git-push-project-')));
 t.after(()=>rmSync(directory,{recursive:true,force:true}));
 f.store.db.prepare('INSERT INTO task_directories(taskId,path) VALUES(?,?)').run(f.task.id,directory);
 f.edit(c=>{c.codex.directories=[directory];});
 let calls=0;
 const run=async(args:string[])=>{calls++;if(args.includes('config'))return 'url.https://other.example/.insteadof';throw Error('unsafe config was ignored');};
 await assert.rejects(gitPush(f.store,f.file,f.task,{requestId:'unsafe',directory,branch:'main',expectedHead:'b'.repeat(40),expectedRemote:'a'.repeat(40)},
   new AbortController().signal,{run}),/git_push_config_unsafe/);
 assert.equal(calls,1);
});

test('owner GitHub writes execute directly without approval messages',async t=>{
 const f=fixture(t);let calls=0;
 const result=await githubApi(f.store,f.file,f.task,post,new AbortController().signal,{fetch:async()=>{calls++;return Response.json({ok:true});}});
 assert.equal((result as any).state,'completed');assert.equal(calls,1);
 assert.equal(f.store.db.prepare("SELECT 1 FROM settings WHERE key LIKE 'mcp-approval:%'").get(),undefined);
 assert.equal(f.store.db.prepare('SELECT count(*) n FROM outbox').get()?.n,0);
});

test('cancelled and finished tasks cannot dispatch GitHub writes',async t=>{
 for(const change of ['cancel','finish']) {
  const f=fixture(t);let calls=0;
  if(change==='cancel')f.store.db.prepare('UPDATE inbox SET cancelRequested=1 WHERE key=?').run(f.task.inboxKey);
  else f.store.db.prepare("UPDATE tasks SET state='succeeded' WHERE id=?").run(f.task.id);
  await assert.rejects(f.call(post,async()=>{calls++;return Response.json({ok:true});}),/github_api_cancelled/);
  assert.equal(calls,0);
 }
});

test('authorized scheduled owner tasks retain read and write permissions including GraphQL',async t=>{
 const f=fixture(t),original=f.store.get('input')!;
 f.store.enqueue({...original,key:'schedule:S-1:123',messageId:'scheduled'});
 f.store.db.prepare('UPDATE tasks SET inboxKey=? WHERE id=?').run('schedule:S-1:123',f.task.id);
 const task={...f.task,inboxKey:'schedule:S-1:123'};let calls=0;
 for(const args of [get,post,{...post,requestId:'graphql',endpoint:'/graphql'}]) {
  const result=await githubApi(f.store,f.file,task,args,new AbortController().signal,{fetch:async()=>{calls++;return Response.json({ok:true});}});
  assert.equal((result as any).state,'completed');
 }
 assert.equal(calls,3);f.edit(c=>{c.feishu.allowedChatIds=['other'];});
 await assert.rejects(githubApi(f.store,f.file,task,{...post,requestId:'revoked'},new AbortController().signal,{fetch:async()=>{throw Error('must not send');}}),/access/);
});

test('simple scopes require one paired owner and never silently replace legacy grants',t=>{
  const f=fixture(t),c=loadConfig(f.file);
  assert.equal(publicGitHubAccess(c.github).mode,'simple');
  assert.doesNotMatch(JSON.stringify(publicGitHubAccess(c.github)),new RegExp(credential));
  for(const github of [{...c.github,ownerUserId:'*'},{...c.github,ownerUserId:undefined},{...c.github,repositories:['org/repo']},{...c.github,allowedUserIds:['alice']},{...c.github,source:'anonymous'}])assert.throws(()=>parseGitHubAccessConfig(github));
  const raw=JSON.parse(readFileSync(f.file,'utf8'));raw.github.ownerUserId='bob';assert.throws(()=>parseConfig(raw,f.file),/github_owner_not_paired/);
  const legacy=parseGitHubAccessConfig({source:'gh',localGh:{executable:'/usr/bin/gh',configDir:'/tmp/gh',login:'owner',userId:42},repositories:[],allowedUserIds:['alice']});
  assert.equal(legacy?.mode,undefined);
});

test('all admitted private and group members can read, write and use GraphQL without repository grants',async t=>{
 for(const type of ['p2p','group'] as const){
  const f=fixture(t,type,'bob');f.edit(c=>{c.github.grants=[];});let requests=0;
  const fetcher:typeof fetch=async(_url,options)=>{requests++;assert.equal(options?.redirect,'error');return Response.json({ok:true});};
  const inputs=[get,{...get,endpoint:'/repos/any/private/contents/file'},post,{...post,method:'PATCH'},{...post,method:'PUT'},{...post,method:'DELETE'},{...post,endpoint:'/graphql'},{...get,endpoint:'/user'},{...get,endpoint:'/orgs/org/members'}];
  for(const [index,args] of inputs.entries())assert.equal((await f.call({...args,requestId:`operation-${index}`},fetcher) as any).state,'completed');
  assert.equal(requests,inputs.length);assertGitHubApiDelivery(f.store,loadConfig(f.file),f.task);
  assert.equal(f.store.db.prepare("SELECT count(*) n FROM settings WHERE key LIKE 'mcp-approval:%'").get()?.n,0);
  const policy=executionPolicy(loadConfig(f.file).codex,loadConfig(f.file).feishu,f.store.get('input')!);
  assert.equal(policy.sandbox,'workspace-write');assert.equal(policy.networkAccess,true);assert.equal(policy.allowLocalCommits,true);
  f.edit(c=>{c.feishu.allowedChatIds=['different'];});
  await assert.rejects(f.call({...post,requestId:'revoked'},fetcher),/access_denied/);
  assert.throws(()=>assertGitHubApiDelivery(f.store,loadConfig(f.file),f.task),/access_denied|access_changed/);
  assert.equal(requests,inputs.length);
 }
});

test('spoofed task identity and foreign organizations fail before HTTP',async t=>{
  let requests=0;const fetcher:typeof fetch=async()=>{requests++;return Response.json({ok:true});};
  for(const [type,user,tenant] of [['p2p','alice','foreign'],['group','bob','foreign']] as const){const f=fixture(t,type,user,tenant);await assert.rejects(f.call(get,fetcher),/github_access_denied/);}
  const f=fixture(t);f.store.db.prepare("UPDATE tasks SET ownerId='bob' WHERE id=?").run(f.task.id);
  await assert.rejects(f.call(post,fetcher),/github_access_denied/);assert.equal(requests,0);
});

test('legacy GitHub receipt migrates only while its original authorization still matches',t=>{
 const f=fixture(t,'group','bob'),c=loadConfig(f.file),target={owner:'org',repo:'repo',pullNumber:1,headSha:'0'.repeat(40)};
 const scope=new ScopedGitHubAdapter(f.store,c.github,undefined,undefined,c.feishu).authorize(target,{taskId:f.task.id,ownerId:'bob',chatId:'chat'});
 const key=`github-api-scope:${f.task.workstreamId}`;
 f.store.db.prepare('INSERT INTO settings VALUES(?,?)').run(key,JSON.stringify([{taskId:f.task.id,scope,endpoint:get.endpoint}]));
 assertGitHubApiDelivery(f.store,c,f.task);
 assert.equal(JSON.parse(String(f.store.db.prepare('SELECT value FROM settings WHERE key=?').get(key)!.value))[0].scopeVersion,2);
 f.edit(c=>{c.github.grants.push({repository:'other/repo',organization:false,userIds:[],chatIds:['other']});});
 assert.doesNotThrow(()=>assertGitHubApiDelivery(f.store,loadConfig(f.file),f.task));
});

test('owner writes execute once, redact secrets and reuse persisted receipts without HTTP',async t=>{
  const f=fixture(t);let writes=0;
  const fetcher:typeof fetch=async(_url,options)=>{writes++;assert.equal(options?.method,'POST');assert.deepEqual(JSON.parse(String(options?.body)),post.body);return Response.json({id:123,body:credential,token:'fresh-secret',nested:{private_key:'hidden'}},{status:201});};
  const first=await f.call(post,fetcher),second=await f.call(post,fetcher);
  assert.deepEqual(second,first);assert.equal(writes,1);assert.doesNotMatch(JSON.stringify(first),/synthetic-github-account-token|fresh-secret|hidden/);
  await assert.rejects(f.call({...post,body:{body:'different'}},fetcher),/request_conflict/);
  assertGitHubApiDelivery(f.store,loadConfig(f.file),f.task);
  f.edit(c=>{c.feishu.allowedChatIds=['different'];});
  await assert.rejects(f.call(post,fetcher),/access_denied/);
  assert.throws(()=>assertGitHubApiDelivery(f.store,loadConfig(f.file),f.task),/access_denied|access_changed/);assert.equal(writes,1);
});

test('unknown writes survive a new connection and block both repeated and renamed requests',async t=>{
  const f=fixture(t);let calls=0;const failing:typeof fetch=async()=>{calls++;throw Error('private transport error '+credential);};
  const result=await f.call(post,failing) as any;assert.equal(result.state,'unknown');
  const another=new Store(join(f.dir,'bot.sqlite'));
  try{assert.equal((await githubApi(another,f.file,f.task,post,new AbortController().signal,{fetch:failing}) as any).state,'unknown');}finally{another.close();}
  await assert.rejects(f.call({...post,requestId:'new-id'},failing),/github_api_unknown_write/);assert.equal(calls,1);
  assert.equal((await f.call(get,async()=>Response.json({id:1})) as any).state,'completed');
});

test('concurrent duplicate writes share one reservation and forged identities cannot use receipts',async t=>{
  const f=fixture(t);let release!:()=>void;const barrier=new Promise<void>(r=>{release=r;});let calls=0;
  const pending=f.call(post,async()=>{calls++;await barrier;return Response.json({id:1});});
  await new Promise(r=>setTimeout(r,5));assert.equal((await f.call(post,async()=>{throw Error('duplicate');}) as any).state,'unknown');
  release();await pending;assert.equal(calls,1);
  f.store.db.prepare("UPDATE inbox SET senderId='impostor' WHERE key='input'").run();
  await assert.rejects(f.call(post,async()=>{throw Error('must not fetch');}),/github_access_denied/);
});

test('ambiguous HTTP failures are not retried, and accepted writes with oversized responses remain accepted',async t=>{
  for(const status of [408,500,502]){
    const f=fixture(t);let calls=0;const fetcher:typeof fetch=async()=>{calls++;return new Response('private upstream body',{status});};
    assert.equal((await f.call(post,fetcher) as any).state,'unknown');
    await assert.rejects(f.call({...post,requestId:'retry'},fetcher),/unknown_write/);assert.equal(calls,1);
  }
  const f=fixture(t);let calls=0;const fetcher:typeof fetch=async()=>{calls++;return new Response('x'.repeat(262145),{status:201});};
  const result=await f.call(post,fetcher) as any;assert.equal(result.state,'completed');assert.equal(result.status,201);
  assert.deepEqual(await f.call(post,fetcher),result);assert.equal(calls,1);
});

test('owner can use REST writes and GraphQL; bad URLs, redirects and cancelled calls cannot bypass the host boundary',async t=>{
  const f=fixture(t);let calls=0;
  const fetcher:typeof fetch=async(_url,options)=>{calls++;assert.equal(options?.redirect,'error');return new Response(null,{status:204});};
  for(const method of ['POST','PUT','PATCH','DELETE'])assert.equal((await f.call({...post,requestId:method,method},fetcher) as any).state,'completed');
  assert.equal((await f.call({...post,requestId:'graphql',endpoint:'/graphql',body:{query:'mutation { fixture }'}},fetcher) as any).state,'completed');
  for(const endpoint of ['https://evil.test','//evil.test','/repos/x/../user','/repos/x/%2e%2e/user','/repos/x/%252e%252e/user','/repos/x/y#fragment','/repos/x/y\\z'])await assert.rejects(f.call({...get,endpoint},fetcher),/invalid_request/);
  const abort=new AbortController();abort.abort();await assert.rejects(f.call({...post,requestId:'cancel'},fetcher,abort.signal),/cancelled/);assert.equal(calls,5);
});

test('authorization is rechecked after account discovery and before private results are returned',async t=>{
  const f=fixture(t);f.edit(c=>{delete c.github.token;c.github.source='gh';c.github.localGh={executable:'/usr/bin/gh',configDir:'/tmp/gh',login:'owner',userId:42};});
  let requests=0;
  const fetcher:typeof fetch=async()=>{requests++;f.edit(c=>{c.feishu.allowedChatIds=['different'];});return Response.json({id:42,login:'owner'});};
  await assert.rejects(githubApi(f.store,f.file,f.task,post,new AbortController().signal,{fetch:fetcher,token:async()=>credential}),/access_denied|access_changed/);assert.equal(requests,1);
  const read=fixture(t);
  await assert.rejects(read.call(get,async()=>{read.edit(c=>{c.feishu.allowedChatIds=['different'];});return Response.json({body:'private'});}),/access_denied|access_changed/);
});

test('local owner configuration replaces grant lists explicitly while preserving credentials and unrelated settings',async t=>{
  const f=fixture(t),local={executable:'/usr/bin/gh',configDir:'/tmp/gh',login:'owner',userId:42};
  f.edit(c=>{c.github={source:'gh',localGh:local,repositories:[],allowedUserIds:[],grants:[{repository:'org/repo',organization:false,userIds:['alice'],chatIds:['chat']}]};});
  const manager=new Management(f.file,{localGh:async()=>local}),before=manager.config();
  const patch={github:{source:'gh',mode:'simple',ownerUserId:'alice',repositories:[],allowedUserIds:[]}};
  const saved=await manager.saveGitHub(before.revision,patch);assert.equal(saved.github.ownerUserId,'alice');assert.equal(saved.github.grants,undefined);
  assert.equal(loadConfig(f.file).codex.networkAccess,true);assert.equal(loadConfig(f.file).feishu.appSecret,'synthetic-feishu');
  await assert.rejects(manager.saveGitHub(saved.revision,{github:{...patch.github,ownerUserId:'bob'}}));
});

test('saving existing simple GitHub settings preserves a configured group repository allowlist',async t=>{
 const f=fixture(t,'group','bob'),manager=new Management(f.file),before=manager.config();
 const grants=structuredClone(before.github.grants);
 await manager.saveGitHub(before.revision,{github:{mode:'simple',source:'token',ownerUserId:'alice',repositories:[],allowedUserIds:[]}});
 assert.deepEqual(loadConfig(f.file).github?.grants,grants);
});

test('shared GitHub settings need no owner binding and preserve the credential when migrating old scopes',async t=>{
 const f=fixture(t,'group','bob'),manager=new Management(f.file),before=manager.config();
 const saved=await manager.saveGitHub(before.revision,{github:{mode:'shared',source:'token',repositories:[],allowedUserIds:[]}});
 assert.equal(saved.github.mode,'shared');assert.equal(saved.github.ownerUserId,undefined);assert.equal(saved.github.grants,undefined);
 assert.equal(loadConfig(f.file).github?.token,credential);
 const result=await f.call(post,async()=>Response.json({ok:true}));assert.equal((result as any).state,'completed');
});

test('public PR reads still work without connected credentials in admitted bot chats',t=>{
 const f=fixture(t),c=loadConfig(f.file),target={owner:'org',repo:'public',pullNumber:1,headSha:'a'.repeat(40)};
 const context={taskId:f.task.id,ownerId:f.task.ownerId,chatId:'chat'};
 for(const github of [undefined,{source:'anonymous' as const,repositories:[],allowedUserIds:[]}])assert.equal(new ScopedGitHubAdapter(f.store,github,undefined,undefined,c.feishu).authorize(target,context),undefined);
});
