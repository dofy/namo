import { execFile } from 'node:child_process';
import { createHash } from 'node:crypto';
import { realpathSync, statSync } from 'node:fs';
import { delimiter, dirname, isAbsolute } from 'node:path';
import { loadConfig } from './config.js';
import { approvalDirectory } from './approvals.js';
import { ScopedGitHubAdapter, GitHubAccessError } from './github-access.js';
import { localGhToken } from './github-local.js';
import type { Store } from './store.js';
import type { Task } from './tasks.js';
import { Tasks } from './tasks.js';

export const GIT_PUSH_TOOL={type:'function',name:'git_push',
  description:'Publish an existing local commit to the connected GitHub repository by fast-forward push. Host keeps credentials private and verifies the remote ref.',
  inputSchema:{type:'object',properties:{
    requestId:{type:'string'},directory:{type:'string'},branch:{type:'string'},
    expectedHead:{type:'string'},expectedRemote:{type:'string'},
  },required:['requestId','directory','branch','expectedHead','expectedRemote'],additionalProperties:false}};
export const GIT_PUSH_INSTRUCTIONS='Use git_push for an existing local Git commit; use github_api for REST and GraphQL. Before calling git_push, check the local HEAD, author and committer, origin repository, and remote branch SHA (github_api can read /repos/{owner}/{repo}/git/ref/heads/{branch}). Supply the same requestId if checking an uncertain call. The host only performs a fast-forward push to the connected GitHub account and verifies the remote ref. Never force push or copy credentials into shell commands. A cancelled or unknown push requires remote verification before another write.';

export class GitPushError extends Error { constructor(readonly code:string){super(code);this.name='GitPushError';} }
interface PushRequest {requestId:string;directory:string;branch:string;expectedHead:string;expectedRemote:string}
type Runner=(args:string[],env:NodeJS.ProcessEnv,signal:AbortSignal)=>Promise<string>;
const sha=/^[0-9a-f]{40}$/i;
function parse(value:unknown):PushRequest {
  if(!value||typeof value!=='object'||Array.isArray(value))throw new GitPushError('git_push_invalid_request');
  const v=value as Record<string,unknown>;
  if(Object.keys(v).some(k=>!['requestId','directory','branch','expectedHead','expectedRemote'].includes(k))
    ||typeof v.requestId!=='string'||!/^[A-Za-z0-9_-]{1,80}$/.test(v.requestId)
    ||typeof v.directory!=='string'||!isAbsolute(v.directory)||v.directory.length>4096
    ||typeof v.branch!=='string'||v.branch.length>200||!/^[A-Za-z0-9][A-Za-z0-9._/-]*$/.test(v.branch)
    ||v.branch.split('/').some(part=>!part||part.startsWith('.')||part.endsWith('.')||part.endsWith('.lock'))||v.branch.includes('..')
    ||typeof v.expectedHead!=='string'||!sha.test(v.expectedHead)
    ||typeof v.expectedRemote!=='string'||!sha.test(v.expectedRemote))throw new GitPushError('git_push_invalid_request');
  return v as unknown as PushRequest;
}
function originRepository(remote:string):{owner:string;repo:string}|undefined {
  const match=/^(?:git@github\.com:|ssh:\/\/git@github\.com\/|https:\/\/github\.com\/)([A-Za-z0-9][A-Za-z0-9-]{0,38})\/([A-Za-z0-9_.-]{1,100}?)(?:\.git)?\/?$/.exec(remote.trim());
  return match?{owner:match[1],repo:match[2]}:undefined;
}
function gitExecutable(preferred?:string):string {
  for(const candidate of preferred?[preferred]:['/opt/homebrew/bin/git','/usr/local/bin/git','/usr/bin/git']){
    if(!candidate||!isAbsolute(candidate))continue;
    try{const real=realpathSync(candidate),stat=statSync(real);if(stat.isFile()&&(stat.mode&0o111))return real;}catch{ /* Try the next fixed path. */ }
  }
  throw new GitPushError('git_push_binary_missing');
}
const runGit=(binary:string):Runner=>(args,env,signal)=>new Promise((resolve,reject)=>{
  execFile(binary,args,{env,signal,timeout:120_000,maxBuffer:64_000,encoding:'utf8',windowsHide:true},(error,stdout)=>{
    if(error)reject(new GitPushError('git_push_command_failed'));else resolve(stdout.trim());
  });
});
interface Receipt {hash:string;state:'sending'|'completed'|'unknown';result?:unknown}
export async function gitPush(store:Store,file:string,task:Task,value:unknown,signal:AbortSignal,
  deps:{run?:Runner;token?:typeof localGhToken}={}):Promise<unknown> {
  const request=parse(value),config=loadConfig(file),source=store.get(task.inboxKey);
  if(!source||!config.github||config.github.source==='anonymous'||signal.aborted)throw new GitPushError('git_push_unavailable');
  let directory:string;
  try{directory=realpathSync(request.directory);}catch{throw new GitPushError('git_push_directory_denied');}
  try{if(approvalDirectory(store,config,task.id,directory)!==directory)throw new Error('directory_changed');}
  catch{throw new GitPushError('git_push_directory_denied');}
  const binary=gitExecutable(config.gitApprovals?.gitBin);
  const runner=deps.run??runGit(binary);
  const localEnv:NodeJS.ProcessEnv={PATH:[dirname(binary),'/usr/bin','/bin'].join(delimiter),LANG:'C',LC_ALL:'C',GIT_CONFIG_NOSYSTEM:'1',GIT_CONFIG_GLOBAL:'/dev/null',GIT_TERMINAL_PROMPT:'0'};
  const local=async(...args:string[])=>runner(['-C',directory,...args],localEnv,signal);
  const configuration=(await local('config','--no-includes','--name-only','--list')).split('\n');
  if(configuration.some(name=>/^(?:url\..*\.(?:insteadof|pushinsteadof)|include(?:if)?\..*|filter\..*\.(?:clean|smudge|process)|core\.(?:fsmonitor|hookspath)|credential(?:\.|$)|http(?:\.|$)|remote\..*\.pushurl)$/i.test(name)))
    throw new GitPushError('git_push_config_unsafe');
  const root=await local('rev-parse','--show-toplevel');
  if(realpathSync(root)!==directory)throw new GitPushError('git_push_directory_denied');
  const remote=originRepository(await local('remote','get-url','origin'));
  if(!remote)throw new GitPushError('git_push_origin_denied');
  const adapter=new ScopedGitHubAdapter(store,config.github,undefined,undefined,config.feishu);
  const target={...remote,pullNumber:1,headSha:request.expectedHead};
  const context={taskId:task.id,ownerId:task.ownerId,chatId:source.chatId};
  const scope=adapter.authorizeStable(target,context);
  if(!scope)throw new GitHubAccessError('github_access_denied');
  if(await local('symbolic-ref','--quiet','--short','HEAD')!==request.branch
    ||await local('rev-parse','HEAD')!==request.expectedHead)throw new GitPushError('git_push_head_changed');
  const key=`git-push:${task.id}:${request.requestId}`;
  const hash=createHash('sha256').update(JSON.stringify({...request,directory,scope})).digest('hex');
  const prior=store.db.prepare('SELECT value FROM settings WHERE key=?').get(key);
  if(prior){const receipt=JSON.parse(String(prior.value)) as Receipt;
    if(receipt.hash!==hash)throw new GitPushError('git_push_request_conflict');
    if(receipt.state==='completed')return receipt.result;
  }
  let credential:string|undefined;
  try{credential=config.github.localGh?await(deps.token??localGhToken)(config.github.localGh,Date.now()+15_000):config.github.token;}
  catch{throw new GitPushError('git_push_credential_missing');}
  if(!credential)throw new GitPushError('git_push_credential_missing');
  const env:NodeJS.ProcessEnv={...localEnv,
    GIT_CONFIG_COUNT:'3',GIT_CONFIG_KEY_0:'http.https://github.com/.extraheader',
    GIT_CONFIG_VALUE_0:`AUTHORIZATION: basic ${Buffer.from(`x-access-token:${credential}`).toString('base64')}`,
    GIT_CONFIG_KEY_1:'core.hooksPath',GIT_CONFIG_VALUE_1:'/dev/null',
    GIT_CONFIG_KEY_2:'credential.helper',GIT_CONFIG_VALUE_2:'',
  };
  const url=`https://github.com/${remote.owner}/${remote.repo}.git`,ref=`refs/heads/${request.branch}`;
  const remoteHead=async()=>{
    const result=await runner(['ls-remote','--exit-code',url,ref],env,signal);
    const lines=result.trim().split('\n');
    const [current,observedRef]=lines[0]?.trim().split(/\s+/,2)??[];
    if(lines.length!==1||observedRef!==ref||!current||!sha.test(current))throw new GitPushError('git_push_remote_unknown');
    return current.toLowerCase();
  };
  const save=(receipt:Receipt)=>store.db.prepare('INSERT INTO settings(key,value) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value').run(key,JSON.stringify(receipt));
  const current=await remoteHead();
  if(current===request.expectedHead.toLowerCase()){
    const result={state:'completed',head:current,repository:`${remote.owner}/${remote.repo}`,branch:request.branch,alreadyPublished:true};
    save({hash,state:'completed',result});return result;
  }
  if(prior) return {state:'unknown',note:'An earlier push may have happened. Verify the remote and local state before any new write.'};
  if(current!==request.expectedRemote.toLowerCase())throw new GitPushError('git_push_remote_changed');
  const latest=loadConfig(file),stillAuthorized=latest.github&&new ScopedGitHubAdapter(store,latest.github,undefined,undefined,latest.feishu).authorizeStable(target,context)===scope;
  try{if(approvalDirectory(store,latest,task.id,directory)!==directory)throw new Error('directory_changed');}
  catch{throw new GitPushError('git_push_directory_denied');}
  if(!stillAuthorized||signal.aborted||store.get(task.inboxKey)?.cancelRequested||new Tasks(store).get(task.id)?.state!=='running')throw new GitPushError('git_push_access_changed');
  store.transaction(()=>{
    const unresolved=store.db.prepare("SELECT 1 FROM settings WHERE key LIKE ? AND key!=? AND json_extract(value,'$.state') IN ('sending','unknown') LIMIT 1")
      .get(`git-push:${task.id}:%`,key);
    if(unresolved||store.db.prepare('SELECT 1 FROM settings WHERE key=?').get(key))throw new GitPushError('git_push_unknown_write');
    save({hash,state:'sending'});
  });
  try {
    await runner(['-C',directory,'push','--porcelain','--no-verify','--',url,`${request.expectedHead}:${ref}`],env,signal);
    const verified=await remoteHead();
    if(verified!==request.expectedHead.toLowerCase())throw new GitPushError('git_push_remote_unknown');
    const result={state:'completed',head:verified,repository:`${remote.owner}/${remote.repo}`,branch:request.branch,alreadyPublished:false};
    save({hash,state:'completed',result});return result;
  } catch {
    save({hash,state:'unknown'});
    return {state:'unknown',note:'The push result is uncertain. Check the remote branch before attempting another write.'};
  }
}
