import { randomBytes, randomUUID } from 'node:crypto';
import type { DeliveryRoute } from './engine.js';
import { FEISHU_CARD_BODY_LIMIT, feishuMessageBody, feishuReplyBody } from './feishu-message-body.js';
import type { Store, Outbox, Incoming } from './store.js';
import { Tasks, type Task } from './tasks.js';
import { digest } from './paths.js';
import { readEvidence } from './evidence.js';
import { hasExecution, taskStateLabel, taskStatus } from './presentation.js';
import { progressState, taskElapsed } from './task-progress.js';
import { cardMarkdown, resultMarkdown, resultCardWidth, resultTable, resultTableSpans, lineOffsets, tableColumnWidths, safeMarkdown, hasMarkdown, openFence } from './richtext.js';
import { Waits, WaitInputError, linkedExternalWait, type TaskWait } from './waits.js';
import { makeRedactor } from './safety.js';
import { savedTitle } from './title-summary.js';

export interface CardEvent { operator?: { open_id?: string; tenant_key?: string }; context?: { open_chat_id?: string; open_message_id?: string }; action?: { value?: { namo?: string } }; }
const plain=(content:string)=>({tag:'plain_text',content});
type TaskCardProgress = ReturnType<typeof progressState>;
type TaskCardAction = { action: string; token: string; label?: string };

function cardButton(action: TaskCardAction) {
  return {tag:'button',text:plain(action.label??(action.action==='cancel'?'停止任务':'查看执行记录')),type:'default',
    behaviors:[{type:'callback',value:{namo:action.token}}],
    ...(action.action==='cancel'?{confirm:{title:plain('停止这项任务？'),text:plain('已发生的操作不会自动撤销。')}}:{})};
}

const muted = (content: string) => ({ tag: 'div', text: { ...plain(content), text_color: 'grey' } });
const literalMarkdown = (text: string) => text.replace(/[\\`*_{}\[\]()#~!>|+\-]/g, '\\$&').replaceAll('<', '＜');

function taskHeading(title: string, status: string, color: string, caption: string, avatar?: string) {
  const heading = [
    { tag: 'markdown', content: `**${literalMarkdown(title)}**`, text_size: 'heading-3' },
    { tag: 'markdown', content: `<text_tag color='${color}'>${status}</text_tag>${caption ? `  <font color='grey'>${caption}</font>` : ''}` },
  ];
  return { tag: 'column_set', element_id: 'task_heading', horizontal_spacing: '12px', columns: [
    ...(avatar ? [{ tag: 'column', width: '68px', vertical_align: 'center', elements: [
      { tag: 'img', img_key: avatar, alt: plain('Namo'), scale_type: 'fit_horizontal', transparent: true, preview: false },
    ] }] : []),
    { tag: 'column', width: 'weighted', weight: 1, vertical_align: 'center', elements: heading },
  ] };
}

function folded(title: string, elements: object[]) {
  return { tag: 'collapsible_panel', expanded: false, header: { title: plain(title), vertical_align: 'center',
    icon: { tag: 'standard_icon', token: 'down-small-ccm_outlined', size: '16px 16px' }, icon_position: 'right', icon_expanded_angle: -180 }, elements };
}

function taskSteps(task: Task, progress: TaskCardProgress): object[] {
  if (!progress.steps?.length) return progress.recent.map(muted);
  const steps = progress.steps;
  const visible = steps.length <= 16 ? steps : [...steps.filter(step => step.status !== 'pending'), ...steps.filter(step => step.status === 'pending')].slice(0, 16);
  const elements: object[] = visible.map(step => {
    const active = step.status === 'inProgress' && !progress.terminal && task.state !== 'waiting';
    const complete = step.status === 'completed';
    const symbol = complete ? '✓' : active ? '●' : '○';
    const tint = complete ? progress.terminal ? 'green' : 'grey' : active ? 'blue' : 'grey';
    const label = literalMarkdown(step.label);
    const content = `<font color='${tint}'>${symbol}</font>  ${active ? `**${label}**` : `<font color='grey'>${label}</font>`}`;
    const time = step.completedAt && task.startedAt ? `第 ${Math.floor(Math.max(0, step.completedAt - task.startedAt) / 60_000) + 1} 分钟` : undefined;
    return { tag: 'column_set', columns: [
      { tag: 'column', width: 'weighted', weight: 1, elements: [{ tag: 'markdown', content }] },
      ...(time ? [{ tag: 'column', width: 'auto', elements: [muted(time)] }] : []),
    ] };
  });
  if (steps.length > visible.length) elements.push(muted(`另有 ${steps.length - visible.length} 个计划步骤`));
  return elements;
}

function progressCardConfig(status: string, title: string | undefined) {
  return { update_multi: true, width_mode: 'compact', summary: { content: title ? `${status} · ${title}` : status } };
}

export function renderProgressCard(task: Task, progress: TaskCardProgress, title: string | undefined, avatar: string | undefined, actions: object[]) {
  const steps = taskSteps(task, progress);
  const started = task.state === 'running' && !['lost', 'finishing', 'execution_failed'].includes(progress.phase);
  const status = started ? '进行中' : progress.label;
  const count = progress.steps?.filter(step => step.status === 'completed').length;
  const caption = progress.steps?.length ? `做完 ${count} / ${progress.steps.length} · ${taskElapsed(task)}`
    : started ? `${progress.label} · ${taskElapsed(task)}` : taskElapsed(task);
  return { schema: '2.0', config: progressCardConfig(status, title), body: { elements: [
    taskHeading(title ?? 'Namo 任务', status, started || task.state === 'queued' ? 'blue' : 'orange', caption, avatar),
    ...(steps.length ? [{ tag: 'hr' }, ...steps] : []), ...progress.notes.map(muted), ...actions,
  ] } };
}

export function renderCompletedProgressCard(task: Task, progress: TaskCardProgress, title: string | undefined,
  avatar: string | undefined, delivery: string | undefined, actions: object[]) {
  const total = progress.steps?.length ?? 0;
  const done = progress.steps?.filter(step => step.status === 'completed').length ?? 0;
  const summary = total ? `${done === total ? total : `${done} / ${total}`} 步 · ` : '';
  const elapsed = task.startedAt ? `${summary}用时 ${taskElapsed(task)}` : '';
  const process = [...taskSteps(task, progress), ...actions];
  const status = taskStateLabel(task.state);
  return { schema: '2.0', config: progressCardConfig(status, title), body: { elements: [
    taskHeading(title ?? 'Namo 任务', status, task.state === 'succeeded' ? 'green' : task.state === 'cancelled' ? 'neutral' : 'orange', elapsed, avatar),
    ...(delivery ? [muted(delivery)] : []), ...(process.length ? [folded('看过程', process)] : []),
  ] } };
}

type ProgressElement = { tag: string; elements?: object[]; actions?: (Record<string, unknown> & { value?: unknown })[] };

export function sharedProgressCard(card: object) {
  const { config: _legacyConfig, elements, ...header } = card as { config: object; elements: ProgressElement[]; header?: object };
  return { schema: '2.0', config: { update_multi: true, width_mode: 'compact' }, ...header, body: { elements: elements.flatMap<object>(element => {
    if (element.tag === 'action') return element.actions!.map(({ value, ...button }) => ({ ...button, behaviors: [{ type: 'callback', value }] }));
    if (element.tag === 'note') return element.elements!.map(text => ({ tag: 'div', text: { ...text, text_size: 'notation' } }));
    return [element];
  }) } };
}

/** Short excerpts are derived from the same task and result, not model-generated claims. */
export function taskTitleSummary(store:Store,task:Task,kind:string,content:string,redact:(text:string)=>string = text=>text):string|undefined {
  const phase=kind==='result'&&task.state==='succeeded'?'result':'task';
  const modelTitle=savedTitle(store,task.id,phase);if(modelTitle)return makeRedactor()(redact(modelTitle));
  const source=kind==='result'&&task.state==='succeeded'?content:store.get(task.inboxKey)?.text??'';
  const safe=makeRedactor()(redact(source)).replace(/https?:\/\/[^\s<>]+/gi,'[链接]')
    .replace(/<[^>]*>/g,' ').replace(/[\u0000-\u001f\u007f-\u009f\u202a-\u202e\u2066-\u2069]/g,c=>c==='\n'?'\n':' ');
  let fenced=false;const lines:string[]=[];
  for(const line of safe.split('\n')) {
    if(/^\s*(?:`{3,}|~{3,})/.test(line)){fenced=!fenced;continue;}if(fenced)continue;
    let text=line.replace(/^\s*(?:#{1,6}\s*|>\s*|[-*+]\s+|\d+[.)]\s+)/,'')
      .replace(/^\[!(?:NOTE|TIP|IMPORTANT|WARNING|CAUTION)\]\s*/i,'')
      .replace(/\[([^\]]+)\]\([^)]*\)/g,'$1').replace(/\*\*|__|~~|`/g,'').replace(/\s+/g,' ').trim();
    if(kind==='result'&&task.state==='succeeded')text=/^(?:.*?)(?:网页标题|页面标题|最终结果|计算结果)(?:为|是)?[：:]\s*(.+)$/.exec(text)?.[1]?.trim()??text;
    if(text&&!/^(?:已完成|完成|结果|总结|任务结果|处理完成|success|done)[：:。.!！]?$/i.test(text))lines.push(text);
  }
  const excerpt=lines[0];if(!excerpt)return;
  const chars=Array.from(excerpt);if(chars.length<=28)return excerpt;
  const prefix=chars.slice(0,28).join('').replace(/\s*\[[^\]]*$/,'').trimEnd();return prefix+'…';
}

/** Only host-generated task rows may introduce Feishu color tags. */
export function renderTaskListCard(content:string): object | undefined {
  const colors: Record<string,string> = {'已完成':'green','排队中':'blue','正在处理':'blue','等待你补充':'orange',
    '未完成':'red','已停止':'grey','执行中断，需核对':'orange','需要核对补充要求':'orange','状态待核对':'grey'};
  const rows=content.split('\n');
  const rendered:string[]=[];
  for(const row of rows) {
    const match=/^(排队中|正在处理|已完成|等待你补充|未完成|已停止|执行中断，需核对|需要核对补充要求|状态待核对)(?: · ([A-Za-z0-9_-]{1,48}))? · `\/task (N-[A-F0-9]{12})`$/.exec(row);
    if(!match)return;
    const [,state,directory,id]=match;
    rendered.push(`<font color='${colors[state]}'>${state}</font>${directory ? ` · ${directory}` : ''} · \`/task ${id}\``);
  }
  if(!rendered.length)return;
  return {schema:'2.0',config:{update_multi:true},body:{elements:[{tag:'markdown',content:rendered.join('\n')}]}};
}
/** Render a bounded subset of Markdown as host-owned layout components. */
export function structuredResult(content: string, tableWidths?: (offset: number) => string[] | undefined): object[] {
  const elements: object[]=[]; let prose: string[]=[]; let fence: string | undefined;
  const flush = () => {
    const block = prose.join('\n').replace(/^(?:[ \t]*\n)+|(?:\n[ \t]*)+$/g, '');
    if (block) elements.push({ tag: 'markdown', content: resultMarkdown(block) });
    prose = [];
  };
  const lines=content.split('\n');
  const offsets = tableWidths ? lineOffsets(content) : [];
  let tables = 0;
  for(let i=0;i<lines.length;i++) {
    const line=lines[i];
    const mark=/^ {0,3}(`{3,}|~{3,})(.*)$/.exec(line);
    if(mark){if(!fence)fence=mark[1];else if(mark[1][0]===fence[0]&&mark[1].length>=fence.length&&!mark[2].trim())fence=undefined;prose.push(line);continue;}
    if(!fence && /^\s{0,3}(?:-{3,}|\*{3,}|_{3,})\s*$/.test(line)) {flush();elements.push({tag:'hr'});continue;}
    const alert=!fence && /^\s*>\s*\[!(NOTE|TIP|IMPORTANT|WARNING|CAUTION)\]\s*(.*)$/i.exec(line);
    if(alert){
      flush(); const body=[alert[2]];
      while(i+1<lines.length && /^\s*>/.test(lines[i+1])) body.push(lines[++i].replace(/^\s*>\s?/,''));
      const labels:Record<string,string>={NOTE:'说明',TIP:'提示',IMPORTANT:'重点',WARNING:'注意',CAUTION:'注意'};
      const label=labels[alert[1].toUpperCase()];
      elements.push({tag:'column_set',columns:[{tag:'column',width:'weighted',weight:1,background_style:'grey-100',elements:[{tag:'markdown',margin:'10px 12px 10px 12px',content:resultMarkdown(`**${label}**\n${body.join('\n')}`)}]}]});
      continue;
    }
    const table = !fence && tables < 5 ? resultTable(lines, i) : undefined;
    if (table) {
      flush();
      const widths = tableWidths?.(offsets[i]) ?? tableColumnWidths(table.headings, table.rows);
      const columns = table.headings.map((heading, index) => ({
        name: `c${index + 1}`, display_name: heading, data_type: 'markdown', width: widths[index],
        horizontal_align: table.alignments[index], vertical_align: 'center',
      }));
      elements.push({
        tag: 'table', columns,
        header_style: { text_align: 'left', background_style: 'grey', bold: true },
        row_height: 'auto', row_max_height: '320px', page_size: Math.min(table.rows.length, 10),
        rows: table.rows.map(cells => Object.fromEntries(columns.map(({ name }, index) => [name, safeMarkdown(cells[index] ?? '')]))),
      });
      tables++;
      i = table.end - 1;
      continue;
    }
    prose.push(line);
  }
  flush(); return elements.length?elements:[{tag:'markdown',content:''}];
}
interface ResultContext { source: 'main' | 'unrecorded'; model?: string; }
function resultProvenance(context: ResultContext) {
  const source = context.source === 'main' ? '主线程' : '来源未记录';
  const model = context.model ? `任务模型：${context.model}` : context.source === 'main' ? '模型未记录' : '模型未确认';
  return { tag: 'div', text: { ...plain(`${source} · ${model}`), text_size: 'notation' } };
}

/** A result comes from the bound top-level Codex turn; child-agent output is
 * not delivered independently. Old or incomplete runs must not acquire an
 * invented source or a model from the current configuration. */
function resultContext(store: Store, task: Task): ResultContext | undefined {
  if (!['succeeded', 'needs_attention'].includes(task.state)) return;
  const run = store.db.prepare(`SELECT id,state,threadId,turnId FROM task_runs
    WHERE taskId=? ORDER BY startedAt DESC,rowid DESC LIMIT 1`).get(task.id);
  if (!run || run.state !== 'succeeded' || typeof run.threadId !== 'string' || !run.threadId
    || typeof run.turnId !== 'string' || !run.turnId) return { source: 'unrecorded' };
  let model: string | undefined;
  try { model = new Tasks(store).reportedModel(task.id, String(run.id)); } catch { /* Legacy invalid metadata remains unknown. */ }
  return { source: 'main', ...(model ? { model } : {}) };
}
export function renderTaskCard(t: Task, content: string, kind: string, part: number, actions: { action:string; token:string; label?: string }[] = [], totals?: ReturnType<typeof progressState>['totals'], context?: ResultContext, questions?: TaskWait['questions'], titleSummary?:string, tableWidths?: (offset: number) => string[] | undefined): object {
  // Retire the live progress surface without competing with the durable result.
  // Do not claim delivery: the independent result send may still be pending.
  if (kind==='progress' && !['queued','running','waiting'].includes(t.state)) {
    const state=t.state==='succeeded'?'处理结束':t.state==='failed'?'执行失败':taskStateLabel(t.state);
    const summary=[`${state} · 用时：${taskElapsed(t)}`,
      ...(totals?[`工具调用 ${totals.total} 次${totals.limited?'（记录有限）':''}`,
        ...(totals.failed?[`失败 ${totals.failed} 次`]:[]),...(totals.unknown?[`未确认 ${totals.unknown} 次`]:[])]:[])].join(' · ');
    return {config:{wide_screen_mode:true,update_multi:true},elements:[{tag:'note',elements:[plain(summary)]}]};
  }
  const state=part?'回复（续）':kind==='external-wait'?'等待外部检查':taskStateLabel(t.state);
  const icon=part?'📝':kind==='external-wait'?'⏳':({queued:'⏳',running:'⏳',waiting:'💬',succeeded:'✅',failed:'⚠️',cancelled:'⏹️',interrupted:'⚠️',needs_attention:'⚠️'} as Record<string,string>)[t.state]??'ℹ️';
  const title=titleSummary?`${icon} ${state} · ${titleSummary}`:`${icon} ${state}`;
  if (kind==='result') return {
    schema:'2.0',config:{update_multi:true,width_mode:resultCardWidth(content)},
    header:{title:plain(title),template:t.state==='succeeded'?'green':t.state==='cancelled'?'grey':'orange'},
    body:{vertical_spacing:'8px',elements:[...structuredResult(content, tableWidths),
      ...(!part&&context?[resultProvenance(context)]:[]),
      ...actions.map(a=>({tag:'button',text:plain(a.label??(a.action==='cancel'?'停止任务':'查看详情')),type:'default',
        behaviors:[{type:'callback',value:{namo:a.token}}],
        ...(a.action==='cancel'?{confirm:{title:plain('停止这项任务？'),text:plain('已发生的操作不会自动撤销。')}}:{})}))]},
  };
  const body=(kind==='result'||kind==='progress'||questions)&&hasMarkdown(content)?{tag:'markdown',content:cardMarkdown(content)}:{tag:'div',text:plain(content)};
  const answers=actions.filter(a=>a.action.startsWith('answer:')),controls=actions.filter(a=>!a.action.startsWith('answer:'));
  const buttons=(group:typeof actions)=>({tag:'action',actions:group.map(a=>({tag:'button',text:plain(a.label??(a.action==='cancel'?'停止任务':'查看详情')),type:a.action.startsWith('answer:')?'primary':'default',value:{namo:a.token},
    ...(a.action==='cancel'?{confirm:{title:plain('停止这项任务？'),text:plain('已发生的操作不会自动撤销。')}}:{})}))});
  const grouped=questions?.flatMap((q,i)=>[{tag:'hr'},{tag:'div',text:plain(`${i+1}. ${q.question}`)}, buttons(answers.filter(a=>a.action.startsWith(`answer:${i}:`)))]) ?? [];
  return {config:{wide_screen_mode:true,update_multi:true},header:{title:plain(title),template:t.state==='succeeded'?'green':t.state==='cancelled'?'grey':kind==='progress'&&['queued','running','waiting'].includes(t.state)?'blue':'orange'},
    elements:[body,
      ...(questions ? [...grouped,{tag:'hr'}] : answers.length?[buttons(answers),{tag:'hr'}]:[]),
      ...(controls.length?[buttons(controls)]:[])]};
}

function hasResultCard(store: Store, task: Task, content: string): boolean {
  return task.state !== 'succeeded' || readEvidence(store,task.id).some(hasExecution)
    || /(?:^|\n)\s*>\s*\[!(?:NOTE|TIP|IMPORTANT|WARNING|CAUTION)\]/i.test(content)
    || resultCardWidth(content) === 'fill';
}

export function resultCardRequestBytes(output: Pick<Outbox, 'chatId' | 'uuid' | 'route'>, payload: string): number {
  const route: DeliveryRoute | undefined = output.route ? JSON.parse(output.route) : undefined;
  const body = route ? feishuReplyBody('interactive', payload, output.uuid, route.thread)
    : feishuMessageBody(output.chatId, 'interactive', payload, output.uuid);
  return Buffer.byteLength(JSON.stringify(body));
}

function cardComponents(value: unknown): number {
  if (!value || typeof value !== 'object') return 0;
  return Object.values(value).reduce<number>((count, child) => count + cardComponents(child), 'tag' in value ? 1 : 0);
}

export class Cards {
  constructor(private store: Store, private canAccess: (task:Task)=>boolean = ()=>true, private directoryDecision?:(id:string,input:Incoming,approve:boolean)=>string, private mcpDecision?:(id:string,input:Incoming,action:'approve'|'reject',always:boolean)=>{ok:boolean;text:string}, private redact:(text:string)=>string = text=>text, private avatar?: string) {}

  /** Pack the still-unsent result as cards before any part reaches the platform. */
  prepareResult(output: Outbox, smallerLimit?: number): Outbox {
    if (output.kind !== 'result' || (!smallerLimit && (output.part !== 0 || output.payload))) return output;
    const task = this.store.db.prepare('SELECT * FROM tasks WHERE inboxKey=?').get(output.inboxKey) as unknown as Task | undefined;
    if (!task) return output;
    return this.store.transaction(() => {
      const allRows = this.store.db.prepare("SELECT * FROM outbox WHERE inboxKey=? AND kind='result' ORDER BY part").all(output.inboxKey) as unknown as Outbox[];
      const rows = allRows.filter(row => row.part >= output.part);
      if (rows[0]?.state !== 'sending' || rows.slice(1).some(row => row.state !== 'pending' || (!smallerLimit && row.payload))) return output;
      const source = rows.map(row => row.content).join('');
      const hasProgress = !!this.store.db.prepare("SELECT 1 FROM outbox WHERE inboxKey=? AND kind='progress' AND mutableProgress=1 AND state='sent'").get(output.inboxKey);
      if (!smallerLimit && !hasProgress && rows.length === 1 && !hasResultCard(this.store, task, source)) return output;

      const title = taskTitleSummary(this.store, task, 'progress', '', this.redact);
      const context = resultContext(this.store, task);
      const token = randomBytes(24).toString('base64url');
      const chars = Array.from(source);
      const earlier = allRows.filter(row => row.part < output.part).map(row => row.content).join('');
      const offsets = [earlier.length];
      for (const char of chars) offsets.push(offsets[offsets.length - 1] + char.length);
      const tables = resultTableSpans(earlier + source);
      const tableStarts = new Map(tables.map(table => [table.start, table.widths]));
      const parts: { content: string; payload: string; uuid: string }[] = [];
      for (let offset = 0; offset < chars.length;) {
        const part = output.part + parts.length;
        const uuid = smallerLimit && !parts.length ? randomUUID() : rows[parts.length]?.uuid ?? randomUUID();
        const start = offsets[offset];
        const table = tables.find(span => start >= span.rowsStart && start < span.end);
        const startsOnLine = offset ? chars[offset - 1] === '\n' : !earlier || earlier.endsWith('\n');
        const continued = startsOnLine ? table : undefined;
        const fence = table ? undefined : openFence(earlier + chars.slice(0, offset).join(''));
        const rowEnd = chars.indexOf('\n', offset);
        const limitEnd = table && !startsOnLine && rowEnd >= 0 ? rowEnd + 1 : chars.length;
        const render = (end: number) => {
          const content = chars.slice(offset, end).join('');
          const prefix = continued?.header ?? (fence ? fence + '\n' : '');
          const card = renderTaskCard(task, prefix + content, 'result', part,
            part ? [] : [{ action: 'details', token, label: '查看执行记录' }], undefined, context, undefined, part ? undefined : title,
            local => tableStarts.get(continued && local < prefix.length ? continued.start : start + local - prefix.length)) as { header?: object; body: object };
          if (hasProgress && !part) delete card.header;
          const payload = JSON.stringify(card);
          const limit = parts.length ? FEISHU_CARD_BODY_LIMIT : smallerLimit ?? FEISHU_CARD_BODY_LIMIT;
          const fits = resultCardRequestBytes({ ...output, uuid }, payload) <= limit && cardComponents(card.body) <= 200;
          return { content, payload, uuid, fits };
        };
        let packed = render(limitEnd);
        if (!packed.fits) {
          const wholeRow = (end: number) => {
            const split = offsets[end];
            const span = tables.find(value => split > value.start && split < value.end);
            if (!span) return end;
            const line = chars.lastIndexOf('\n', end - 1) + 1;
            return offsets[line] > span.rowsStart ? line : Math.max(offset, offsets.indexOf(span.start));
          };
          const findEnd = (boundary: (end: number) => number) => {
            let low = offset + 1, high = limitEnd - 1, end = offset;
            while (low <= high) {
              const middle = Math.floor((low + high) / 2);
              const candidate = boundary(middle);
              if (candidate <= offset || render(candidate).fits) { end = Math.max(end, candidate); low = middle + 1; }
              else high = middle - 1;
            }
            return end;
          };
          // Only a single row larger than the budget needs a character-level cut.
          const end = findEnd(wholeRow);
          const boundaryEnd = end > offset ? end : findEnd(end => end);
          if (boundaryEnd === offset) {
            if (smallerLimit) return output;
            throw Error('result_card_budget_exhausted');
          }
          const nearEnd = offset + (boundaryEnd - offset) * 0.9;
          const lastNewline = chars.lastIndexOf('\n', boundaryEnd - 1) + 1;
          const boundary = lastNewline === boundaryEnd ? boundaryEnd : wholeRow(lastNewline > nearEnd ? lastNewline : chars.lastIndexOf(' ', boundaryEnd - 1) + 1);
          const atBoundary = boundary > nearEnd ? render(boundary) : undefined;
          packed = atBoundary?.fits ? atBoundary : render(boundaryEnd);
        }
        parts.push(packed);
        offset += Array.from(packed.content).length;
      }

      if (smallerLimit && parts[0]!.content.length >= output.content.length) return output;
      const replace = this.store.db.prepare('UPDATE outbox SET content=?,payload=?,uuid=? WHERE id=?');
      const append = this.store.db.prepare("INSERT INTO outbox(inboxKey,chatId,kind,part,content,payload,uuid,createdAt,route) VALUES(?,?,'result',?,?,?,?,?,?)");
      for (const [index, packed] of parts.entries()) {
        const row = rows[index];
        if (row) replace.run(packed.content, packed.payload, packed.uuid, row.id);
        else append.run(output.inboxKey, output.chatId, output.part + index, packed.content, packed.payload, packed.uuid, Date.now(), output.route ?? null);
      }
      this.store.db.prepare("DELETE FROM outbox WHERE inboxKey=? AND kind='result' AND part>=?").run(output.inboxKey, output.part + parts.length);
      if (output.part === 0) {
        this.store.db.prepare('DELETE FROM card_actions WHERE outboxId=?').run(output.id);
        this.store.db.prepare('INSERT INTO card_actions(token,outboxId,taskId,action,inputVersion,expiresAt) VALUES(?,?,?,?,?,?)')
          .run(token, output.id, task.id, 'details', task.inputVersion, Date.now() + 900_000);
      }
      if (smallerLimit) this.store.db.prepare("UPDATE outbox SET state='pending',sendStartedAt=NULL WHERE id=?").run(output.id);
      const { content, payload, uuid } = parts[0]!;
      return { ...output, content, payload, uuid };
    });
  }

  prepare(output: Outbox): object | undefined {
    if(output.payload) {const p=JSON.parse(output.payload);return p.textOnly||p.noCard?undefined:p;}
    if(!['progress','result'].includes(output.kind) && !output.kind.startsWith('wait:') && !output.kind.startsWith('directory-approval:') && !output.kind.startsWith('mcp-approval:')) return;
    const task=this.store.db.prepare('SELECT * FROM tasks WHERE inboxKey=?').get(output.inboxKey) as unknown as Task|undefined;
    if(!task) return;
    return this.store.transaction(()=>{
      if(output.kind.startsWith('mcp-approval:')) {
        const id=output.kind.slice('mcp-approval:'.length),source=this.store.get(task.inboxKey);
        if(!/^MA-[A-F0-9]{12}$/.test(id)||output.part||!source||this.store.db.prepare('SELECT 1 FROM outbox WHERE inboxKey=? AND kind=? AND part>0').get(output.inboxKey,output.kind))return;
        let approval: {taskId?:string;ownerId?:string;state?:string;expiresAt?:number;connection?:string;tool?:string;approverId?:string};
        try {approval=JSON.parse(String(this.store.db.prepare('SELECT value FROM settings WHERE key=?').get(`mcp-approval:${id}`)?.value));}catch{return;}
        if(approval.taskId!==task.id||approval.ownerId!==task.ownerId||approval.approverId||approval.state!=='pending'||typeof approval.expiresAt!=='number'||approval.expiresAt<=Date.now())return;
        const instructions=output.content.lastIndexOf('\n\n回复“确认操作 ');
        if(instructions<0)return;
        const cardContent=output.content.slice(0,instructions);
        const permanent=approval.connection==='ego-browser'&&['task_browser_access','press'].includes(approval.tool??'')&&source.envelope?.chatType==='p2p';
        const actions=[{action:'approve',label:'本次允许'},...(permanent?[{action:'always',label:'永久允许'}]:[]),{action:'reject',label:'拒绝'}].map(a=>({...a,token:randomBytes(24).toString('base64url')}));
        for(const a of actions)this.store.db.prepare('INSERT INTO card_actions(token,outboxId,taskId,action,inputVersion,expiresAt) VALUES(?,?,?,?,?,?)').run(a.token,output.id,task.id,`mcp-${a.action}:${id}`,task.inputVersion,approval.expiresAt);
        const payload={config:{wide_screen_mode:true,update_multi:true},header:{title:plain('操作需要确认'),template:'orange'},elements:[{tag:'markdown',content:cardMarkdown(cardContent)},{tag:'action',actions:actions.map(a=>({tag:'button',text:plain(a.label),type:a.action==='approve'?'primary':'default',value:{namo:a.token},...(a.action==='always'?{confirm:{title:plain('永久允许浏览器操作？'),text:plain('未来同一私聊可打开、快照、点击、填写及按键，包括已登录网站。可发送“撤销浏览器永久授权”撤销。')}}:{})}))}]};
        this.store.db.prepare('UPDATE outbox SET payload=? WHERE id=?').run(JSON.stringify(payload),output.id);return payload;
      }
      if(output.kind.startsWith('directory-approval:')) {
        const id=output.kind.slice('directory-approval:'.length);
        if(!/^DIR-[A-F0-9]{12}$/.test(id)||output.part)return;
        const actions=['approve','reject'].map(action=>({action,token:randomBytes(24).toString('base64url')}));
        for(const a of actions)this.store.db.prepare('INSERT INTO card_actions(token,outboxId,taskId,action,inputVersion,expiresAt) VALUES(?,?,?,?,?,?)')
          .run(a.token,output.id,task.id,`directory-${a.action}:${id}`,task.inputVersion,Date.now()+24*60*60_000);
        const payload={config:{wide_screen_mode:true},header:{title:plain('目录访问确认'),template:'orange'},elements:[
          {tag:'div',text:plain(output.content)}, {tag:'action',actions:actions.map(a=>({tag:'button',text:plain(a.action==='approve'?'确认':'拒绝'),type:a.action==='approve'?'primary':'default',value:{namo:a.token}}))}]};
        this.store.db.prepare('UPDATE outbox SET payload=? WHERE id=?').run(JSON.stringify(payload),output.id);return payload;
      }
      if(output.kind==='result'&&!hasResultCard(this.store,task,output.content)) {
        this.store.db.prepare('UPDATE outbox SET payload=? WHERE id=?').run(JSON.stringify({noCard:true}),output.id);
        return;
      }
      const wait=output.kind.startsWith('wait:')?new Waits(this.store).get(output.kind.slice(5)):undefined;
      const choices=wait?.state==='open'&&wait.taskId===task.id&&wait.inputVersion===task.inputVersion?wait.choices:undefined;
      const questions=wait?.state==='open'&&wait.taskId===task.id&&wait.inputVersion===task.inputVersion?wait.questions:undefined;
      const actions=output.part?[]:[...(questions ? questions.flatMap((q,i)=>q.choices.map((label,j)=>({action:`answer:${i}:${j}`,label}))) : (choices??[]).map((label,index)=>({action:`answer:${index}`,label}))),{action:'details'},
        ...(['queued','running','waiting'].includes(task.state)?[{action:'cancel'}]:[])].map(a=>({...a,token:randomBytes(24).toString('base64url')}));
      for(const a of actions) this.store.db.prepare('INSERT INTO card_actions(token,outboxId,taskId,action,inputVersion,expiresAt) VALUES(?,?,?,?,?,?)')
        .run(a.token,output.id,task.id,a.action,task.inputVersion,Date.now()+900_000);
      const progress=output.kind==='progress'?progressState(this.store,task):undefined;
      const content=progress?progress.content:(choices||questions)&&!output.part?`${wait!.question}\n\n${questions?'请回答全部问题后继续；也可以引用消息一次回复全部答案。':'点击下面的答案继续，也可以引用这条消息自由回复。'}`:output.content;
      const prefix=output.part?this.store.db.prepare('SELECT content FROM outbox WHERE inboxKey=? AND kind=? AND part<? ORDER BY part').all(output.inboxKey,output.kind,output.part).map(row=>String(row.content)).join(''):'';
      const fence=output.kind==='result'?openFence(prefix):undefined;
      const display=(fence?fence+'\n':'')+content;
      const title = taskTitleSummary(this.store,task,output.kind,output.content,this.redact);
      const payload = progress && !progress.terminal
        ? renderProgressCard(task, progress, title, this.avatar, actions.map(cardButton))
        : renderTaskCard(task,display,wait&&linkedExternalWait(this.store,wait.id)?'external-wait':output.kind,output.part,actions,progress?.totals,output.kind==='result'?resultContext(this.store,task):undefined,output.part?undefined:questions,title);
      const card = progress?.terminal ? sharedProgressCard(payload) : payload;
      this.store.db.prepare('UPDATE outbox SET payload=? WHERE id=?').run(JSON.stringify(card),output.id);
      return card;
    });
  }
  accept(event: CardEvent): { toast: { type:'info'|'error';content:string } } {
    const result=(content:string,error=false)=>({toast:{type:error?'error' as const:'info' as const,content}});
    const token=event.action?.value?.namo;
    if(typeof token!=='string'||token.length>100) return result('操作无效',true);
    return this.store.transaction(()=>{
      const a=this.store.db.prepare(`SELECT a.*,t.ownerId,t.state,t.inputVersion AS currentVersion,o.platformId,o.kind AS outputKind,i.chatId AS deliveryChat
        FROM card_actions a JOIN tasks t ON t.id=a.taskId JOIN outbox o ON o.id=a.outboxId JOIN inbox i ON i.key=o.inboxKey WHERE a.token=?`).get(token);
      // Task stores chatKey; delivery's verified chatId is the callback channel identity.
      if(!a||a.ownerId!==event.operator?.open_id||a.deliveryChat!==event.context?.open_chat_id||!a.platformId||a.platformId!==event.context?.open_message_id) return result('无权操作这项任务',true);
      if(a.usedAt) return result('这次操作已经处理，可以询问最新任务状态');
      if(Number(a.expiresAt)<Date.now()) return result('按钮已过期，可以询问任务状态或让我停止任务',true);
      const tasks=new Tasks(this.store),task=tasks.get(String(a.taskId))!;
      if (!this.canAccess(task)) return result('任务访问权限已变化，请联系管理员。',true);
      if(String(a.action).startsWith('mcp-')) {
        const match=/^mcp-(approve|always|reject):(MA-[A-F0-9]{12})$/.exec(String(a.action));
        const source=this.store.get(task.inboxKey);
        if(!match||!source||!this.mcpDecision||a.inputVersion!==a.currentVersion||task.state!=='running')return result('审批已结束或任务已变化。',true);
        const input:Incoming={...source,senderId:String(a.ownerId),chatId:String(a.deliveryChat),envelope:{...source.envelope,version:1,type:'text',kind:'instruction',scopeKey:task.scopeKey,materials:[],limitations:[]}};
        const decision=this.mcpDecision(match[2],input,match[1]==='reject'?'reject':'approve',match[1]==='always');
        if(!decision.ok)return result(decision.text,true);
        this.store.db.prepare('UPDATE card_actions SET usedAt=? WHERE token=?').run(Date.now(),token);
        return result(decision.text);
      }
      if(String(a.action).startsWith('directory-')) {
        const match=/^directory-(approve|reject):(DIR-[A-F0-9]{12})$/.exec(String(a.action));
        const source=this.store.get(task.inboxKey);
        if(!match||!source||!this.directoryDecision)return result('目录确认暂不可用。',true);
        const input:Incoming={...source,key:`card-directory:${digest(token)}`,senderId:String(a.ownerId),chatId:String(a.deliveryChat),envelope:{...source.envelope!,type:'card_action',kind:'instruction'}};
        const answer=this.directoryDecision(match[2],input,match[1]==='approve');
        if(!answer.startsWith('已确认')&&!answer.startsWith('已拒绝'))return result(answer,true);
        this.store.db.prepare('UPDATE card_actions SET usedAt=? WHERE token=?').run(Date.now(),token);
        return result(answer);
      }
      if(String(a.action).startsWith('answer:')) {
        const waits=new Waits(this.store),w=String(a.outputKind).startsWith('wait:')?waits.get(String(a.outputKind).slice(5)):undefined;
        const groupMatch=/^answer:(\d+):(\d+)$/.exec(String(a.action));
        if (groupMatch) {
          if(!w || w.taskId!==task.id || w.state!=='open' || task.state!=='waiting' || a.inputVersion!==a.currentVersion) return result('这次问题已结束或任务已变化，请查看最新问题。',true);
          const key=`card-wait:${digest(token)}`;
          const input:Incoming={key,messageId:key,chatId:String(a.deliveryChat),chatKey:task.chatKey,senderId:String(a.ownerId),text:'',envelope:{...this.store.get(task.inboxKey)?.envelope,version:1,type:'card_action',kind:'instruction',scopeKey:task.scopeKey,materials:[],limitations:[]}};
          try {
            const complete=waits.answerChoice(w,input,Number(groupMatch[1]),Number(groupMatch[2]));
            this.store.db.prepare('UPDATE card_actions SET usedAt=? WHERE token=?').run(Date.now(),token);
            return result(complete?'全部回答已保存，继续原任务':'回答已保存，请继续回答其他问题');
          } catch(e) {if(e instanceof WaitInputError)return result(e.message,true);throw e;}
        }
        const index=Number(String(a.action).slice(7)),choice=w?.choices?.[index];
        if(!w||w.taskId!==task.id||w.state!=='open'||task.state!=='waiting'||a.inputVersion!==a.currentVersion||!Number.isInteger(index)||choice===undefined)
          return result('这次问题已结束或任务已变化，请查看最新问题。',true);
        const key=`card-wait:${digest(token)}`;
        const input:Incoming={key,messageId:key,chatId:String(a.deliveryChat),chatKey:task.chatKey,senderId:String(a.ownerId),text:choice,
          envelope:{...this.store.get(task.inboxKey)?.envelope,version:1,type:'card_action',kind:'instruction',scopeKey:task.scopeKey,materials:[],limitations:[]}};
        try {
          this.store.transaction(()=>{
            if(!this.store.enqueue(input))throw new WaitInputError('这次回答已经处理。');
            waits.answer(w,input,choice);
            this.store.db.prepare("UPDATE inbox SET state='linked' WHERE key=?").run(key);
            this.store.db.prepare('UPDATE card_actions SET usedAt=? WHERE token=?').run(Date.now(),token);
          });
        }catch(e){if(e instanceof WaitInputError)return result(e.message,true);throw e;}
        return result(`已选择：${choice}`);
      }
      if(a.action==='cancel'&&(!['queued','running','waiting'].includes(task.state)||a.inputVersion!==a.currentVersion)) return result('任务已变化，请查看最新状态后操作',true);
      if(a.action==='cancel'&&!tasks.cancel(task)) return result('运行已结束或失联，没有再发出停止请求；请查看任务状态，失联运行需在本机核对',true);
      this.store.db.prepare('UPDATE card_actions SET usedAt=? WHERE token=?').run(Date.now(),token);
      if(a.action==='cancel') return result('已请求停止；已发生的操作不会撤销');
      this.store.addOutput(task.inboxKey,`card-status:${digest(token).slice(0,16)}`,taskStatus(this.store,task));
      return result('任务详情已加入回复队列');
    });
  }
}
