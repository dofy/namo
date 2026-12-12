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
  description:'Publish an existing local commit to GitHub. Use this host tool whenever a task asks to push or publish a commit, including scheduled tasks; shell git push has no host credentials. expectedRemote is the remote branch commit SHA, never an origin URL or owner/repo. Fast-forward only, with remote verification.',
  inputSchema:{type:'object',properties:{
    requestId:{type:'string',description:'Stable idempotency key for this one publication attempt; reuse it only to check an uncertain result.'},
    directory:{type:'string',description:'Absolute path to the approved local Git repository root.'},
    branch:{type:'string',description:'Checked-out local branch to publish, for example main.'},
    expectedHead:{type:'string',pattern:'^[0-9a-fA-F]{40}$',description:'Full 40-character hexadecimal SHA of the local HEAD commit (git rev-parse HEAD).'},
    expectedRemote:{type:'string',pattern:'^[0-9a-fA-F]{40}$',description:'Full 40-character hexadecimal SHA currently at the remote branch. Use github_api GET /repos/{owner}/{repo}/git/ref/heads/{branch} and its object.sha, or git ls-remote. This is NOT a URL, remote name, owner/repo, or branch name.'},
  },required:['requestId','directory','branch','expectedHead','expectedRemote'],additionalProperties:false}};
export const GIT_PUSH_INSTRUCTIONS='用户要求推送、发布或提交到 GitHub 时（包括定时任务），先在本地完成提交，再调用 git_push 发布。不要在 Bash 中执行 git push：沙箱没有宿主凭据，SSH、DNS 或凭据失败不能证明宿主推送不可用。调用前核对本地 HEAD、作者和提交者、origin 仓库及远端分支 SHA；远端可用 github_api 查询 /repos/{owner}/{repo}/git/ref/heads/{branch}，把返回的 object.sha（完整 40 位十六进制）填入 expectedRemote。expectedRemote 不是 origin URL、owner/repo 或分支名。git_push 会通过宿主凭据执行快进推送、核实远端并安全同步本地 origin 分支引用；若结果的 trackingUpdated 为 false，应如实说明本地引用尚未同步，不要让用户代为执行 fetch。用同一个 requestId 查询结果不明的调用；取消或结果不明时先核对远端，不要直接再次写入。不得强推或把凭据放入 shell 命令。';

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
    ||typeof v.expectedHead!=='string'||!sha.test(v.expectedHead))throw new GitPushError('git_push_invalid_request');
  if(typeof v.expectedRemote!=='string'||!sha.test(v.expectedRemote))throw new GitPushError('git_push_expected_remote_invalid');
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
  const syncTracking=async(head:string):Promise<boolean>=>{
    const tracking=`refs/remotes/origin/${request.branch}`,missing='0'.repeat(40);
    let previous:string;
    try{previous=(await local('rev-parse','--verify',tracking)).toLowerCase();}
    catch{previous=missing;}
    if(!sha.test(previous))return false;
    if(previous===head)return true;
    if(previous!==missing){
      try{await local('merge-base','--is-ancestor',previous,head);}
      catch{return false;}
    }
    try{await local('update-ref',tracking,head,previous);return true;}
    catch{return false;}
  };
  const save=(receipt:Receipt)=>store.db.prepare('INSERT INTO settings(key,value) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value').run(key,JSON.stringify(receipt));
  const current=await remoteHead();
  if(current===request.expectedHead.toLowerCase()){
    const result={state:'completed',head:current,repository:`${remote.owner}/${remote.repo}`,branch:request.branch,alreadyPublished:true,
      trackingUpdated:await syncTracking(current)};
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
    const result={state:'completed',head:verified,repository:`${remote.owner}/${remote.repo}`,branch:request.branch,alreadyPublished:false,
      trackingUpdated:await syncTracking(verified)};
    save({hash,state:'completed',result});return result;
  } catch {
    save({hash,state:'unknown'});
    return {state:'unknown',note:'The push result is uncertain. Check the remote branch before attempting another write.'};
  }
}
