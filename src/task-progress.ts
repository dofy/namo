import type { Store } from './store.js';
import type { Task } from './tasks.js';
import { readProgress, progressTotals, type PublicProgress } from './public-progress.js';
import { readEvidence, recentEvidenceLines } from './evidence.js';

export type ActivityPhase = 'connecting' | 'working' | 'command' | 'file' | 'tool' | 'answering';
const labels: Record<string, string> = { queued:'排队中', connecting:'正在连接执行器', working:'正在处理', command:'正在运行命令', file:'正在修改文件', tool:'正在调用工具', answering:'正在整理回复', waiting:'等待你补充', succeeded:'已完成', failed:'执行失败', cancelled:'已停止', interrupted:'运行中断', needs_attention:'需要核对', lost:'执行器失联', finishing:'执行已结束，正在整理回复', execution_failed:'执行未完成，正在整理结果' };
export function taskElapsed(task:Task, now=Date.now()):string {
  if (!task.startedAt) return '尚未开始';
  const seconds=Math.max(0,Math.floor(((task.finishedAt??now)-task.startedAt)/1000));
  return seconds<60?`${seconds} 秒`:seconds<3600?`${Math.floor(seconds/60)} 分 ${seconds%60} 秒`:`${Math.floor(seconds/3600)} 小时 ${Math.floor(seconds%3600/60)} 分 ${seconds%60} 秒`;
}
export function recordActivity(store: Store, runId: string, phase: ActivityPhase): void {
  store.db.prepare('INSERT INTO run_activity(runId,phase,updatedAt) VALUES(?,?,?) ON CONFLICT(runId) DO UPDATE SET phase=excluded.phase,updatedAt=excluded.updatedAt').run(runId,phase,Date.now());
}
export function progressState(store: Store, task: Task, now = Date.now(), timeZone = Intl.DateTimeFormat().resolvedOptions().timeZone): {
  phase: string; label: string; content: string; terminal: boolean; revision: string;
  steps?: PublicProgress['steps']; recent: string[]; notes: string[]; totals?: ReturnType<typeof progressTotals>;
} {
  const run = store.db.prepare(`SELECT r.id,a.phase,a.updatedAt,j.state AS worker,j.updatedAt AS heartbeat FROM task_runs r LEFT JOIN run_activity a ON a.runId=r.id LEFT JOIN runner_jobs j ON j.runId=r.id WHERE r.taskId=? ORDER BY r.rowid DESC LIMIT 1`).get(task.id);
  const terminal = !['queued','running','waiting'].includes(task.state);
  const phase = terminal || task.state !== 'running' ? task.state : run?.worker === 'lost' ? 'lost'
    : run?.worker === 'completed' ? 'finishing' : run?.worker === 'failed' ? 'execution_failed' : String(run?.phase ?? 'connecting');
  const label = labels[phase] ?? '状态待核对';
  const executing = task.state==='running'&&!['lost','finishing','execution_failed'].includes(phase);
  const stamp = (time: number) => new Intl.DateTimeFormat('sv-SE', {timeZone,year:'numeric',month:'2-digit',day:'2-digit',
    hour:'2-digit',minute:'2-digit',second:'2-digit',hourCycle:'h23'}).format(time);
  const elapsed = taskElapsed(task,now);
  const progress = run ? readProgress(store,String(run.id)) : undefined;
  const amendments=store.db.prepare("SELECT version,dispatch FROM task_messages WHERE taskId=? AND role='revision' ORDER BY version").all(task.id);
  const revision=`${task.inputVersion}:${run?.id??''}:${phase}:${progress?.revision??0}:${amendments.map(a=>`${a.version}:${a.dispatch}`).join(',')}`;
  const times=[`**开始时间**：${task.startedAt?stamp(task.startedAt):'尚未开始'}`,
    ...(terminal&&task.finishedAt?[`**结束时间**：${stamp(task.finishedAt)}`]:[]),`本地时间 · ${timeZone}`];
  if(terminal){
    const totals=progressTotals(store,task.id),plan=totals.plan;
    const activity = activityLines(progress);
    const recent = totals.steps?.length || activity.length ? activity : recentEvidenceLines(store, task.id);
    return {phase,label,terminal,revision,totals,steps:totals.steps,recent,notes:[],content:[`**${label} · 总用时：${elapsed}**`,times.join('\n'),
      '**执行统计**',
      plan?`📋 计划步骤：${plan.completed} / ${plan.total} 已完成（模型计划）`:'📋 计划步骤：未提供结构化计划',
      `🔧 已记录工具步骤：${totals.total} 次${totals.limited?'（记录有限）':''}`,
      `✅ 成功 ${totals.succeeded} · ❌ 失败 ${totals.failed} · ⚪ 未确认 ${totals.unknown}`,
      totals.limited?'统计仅包含留存的工具事件，不能视为完整总量。':null,
      '工具成功仅表示调用成功或命令正常退出；最终结果以独立结果消息为准。'].filter(Boolean).join('\n\n')};
  }
  // Public text stays literal inside the host-owned Markdown layout.
  const literal=(text:string)=>text.replace(/[\\`*_{}\[\]()#~!>|+-]/g,'\\$&');
  const grouped:{line:string;count:number}[]=[];
  for(const e of progress?.events??[]){
    const icon=e.kind==='plan'?'📋':e.kind==='commentary'?'💬':e.status==='running'?'⚙️':e.status==='failed'?'❌':e.outcome==='success'?'✅':'⏹';
    const text=Array.from(e.text),line=`${icon} ${literal(text.slice(0,70).join(''))}${text.length>70?'…':''}`;
    const last=grouped.at(-1);if(last?.line===line)last.count++;else grouped.push({line,count:1});
  }
  const files = run ? readEvidence(store,task.id).find(e=>e.runId===run.id)?.items
    .filter(i=>i.kind==='files'&&i.status==='completed').flatMap(i=>(i.files??[]).map(f=>f.path))??[] : [];
  const stale=executing&&run?.heartbeat&&now-Number(run.heartbeat)>30_000;
  const latest=amendments.at(-1);
  const amendmentStatus=latest ? ({pending:task.state==='queued'?'已保存，开工时一并处理':'已保存，等待提交',submitting:'正在提交给执行器',accepted:'执行器已接受',applied:'已加入任务',unknown:'提交结果不明，请询问任务状态',rejected:'未被执行器接受，请询问任务状态',not_active:'未被当前轮接受，请询问任务状态'} as Record<string,string>)[String(latest.dispatch)]??'状态待核对' : null;
  const notes = [amendmentStatus ? `最新补充：${amendmentStatus}` : '', stale ? '执行器心跳已过期，状态待核对。' : ''].filter(Boolean);
  return {phase,label,terminal,revision,steps:progress?.steps,recent:activityLines(progress),notes,content:[`**当前**：${label} · ⏱ **${elapsed}**`,times.join('\n'),
    amendmentStatus?`**最新补充**：${amendmentStatus}`:null,
    grouped.length?'**最近进展**\n'+grouped.map(e=>`- ${e.line}${e.count>1?` × ${e.count}`:''}`).join('\n'):null,
    files.length?'**已应用文件补丁**\n'+[...new Set(files)].slice(-3).map(f=>`- ${literal(Array.from(f).slice(0,60).join(''))}`).join('\n'):null,
    stale?'⚠️ 执行器心跳已过期，执行状态待核对。':null,
    executing&&now-Number(progress?.updatedAt??run?.updatedAt??now)>=30_000
      ?stale?'执行状态待核对，暂无新的公开进展。':'仍在运行，暂无新的公开进展。':null,
    `**最近活动**：${run?.updatedAt?stamp(Number(run.updatedAt)):'尚无执行事件'}\n**状态核对**：${stamp(now)}`].filter(Boolean).join('\n\n')};
}

function activityLines(progress?: PublicProgress): string[] {
  return [...new Set(progress?.events.filter(event => event.kind !== 'plan').map(event => event.text) ?? [])].slice(-3);
}
