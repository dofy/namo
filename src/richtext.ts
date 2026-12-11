/** Display-only parsing. Source answers remain unchanged in output_sources. */
type Node = { tag: 'text'; text: string; style?: string[] } | { tag: 'a'; text: string; href: string };
const literal = (text: string): Node => ({ tag: 'text', text });
export function inline(text: string): Node[] {
  const out: Node[] = []; const pattern = /(`[^`\n]+`|\*\*[^*\n]+\*\*|\[[^\]\n]+\]\(https?:\/\/[^\s)]+\))/g;
  let cursor = 0;
  for (const match of text.matchAll(pattern)) {
    if (match.index! > cursor) out.push(literal(text.slice(cursor, match.index)));
    const token = match[0];
    if (token.startsWith('`')) out.push({ tag: 'text', text: token.slice(1, -1), style: ['code'] });
    else if (token.startsWith('**')) out.push({ tag: 'text', text: token.slice(2, -2), style: ['bold'] });
    else { const link = /^\[([^\]]+)\]\((.+)\)$/.exec(token)!;
      try { const url = new URL(link[2]); out.push(['http:', 'https:'].includes(url.protocol) && !url.username && !url.password ? { tag: 'a', text: link[1], href: url.href } : literal(token)); }
      catch { out.push(literal(token)); }
    }
    cursor = match.index! + token.length;
  }
  if (cursor < text.length) out.push(literal(text.slice(cursor)));
  return out.length ? out : [literal(' ')];
}
export const hasMarkdown=(text:string)=> /(?:\*\*|`|~~|(?<!\w)_[^_\n]+_(?!\w)|(?<!\w)\*[^*\n]+\*(?!\w)|\[[^\]]+\]\(|(?:^|\n)\s{0,3}(?:#{1,6}\s|>\s?|[-+*]\s|[0-9]+[.)]\s|~{3,}|\|.*\|)|(?:^|\n)\s*:?-{3,}:?\s*\|)/.test(text);
export const plainMessage=(text:string)=>displayBreaks(text).replace(/<(?=\/?at\b)/gi,'<\u200b');
export function openFence(text:string):string|undefined {
  let fence:string|undefined;
  for(const line of text.split('\n')){
    const match=/^ {0,3}(`{3,}|~{3,})(.*)$/.exec(line);
    if(!match)continue;
    if(!fence)fence=match[1];
    else if(match[1][0]===fence[0]&&match[1].length>=fence.length&&!match[2].trim())fence=undefined;
  }
  return fence;
}
export function fenceState(text:string):boolean {return !!openFence(text);}
const balanceFences=(text:string):string=>{const fence=openFence(text);return text+(fence?'\n'+fence:'');};
/** Transform prose only: code fences must keep their literal contents. */
function proseLines(text:string, transform:(line:string,index:number,lines:string[])=>string, code = (line:string)=>line):string {
  let fence:{mark:string;length:number}|undefined;
  const lines=text.split('\n');
  return lines.map((line,index)=>{
    const match=/^ {0,3}(`{3,}|~{3,})(.*)$/.exec(line);
    if(fence){if(match&&match[1][0]===fence.mark&&match[1].length>=fence.length&&!match[2].trim()){fence=undefined;return line;}return code(line);}
    if(match){fence={mark:match[1][0],length:match[1].length};return line;}
    return transform(line,index,lines);
  }).join('\n');
}

/** Treat model-written HTML break tags as display line breaks, never as markup. */
function displayBreaks(text:string):string {
  return proseLines(text,line=>{
    let result='', index=0;
    while(index<line.length){
      if(line[index]==='`'){
        let end=index+1;
        while(line[end]==='`')end++;
        const mark=line.slice(index,end);
        let close=line.indexOf(mark,end);
        while(close!==-1 && (line[close-1]==='`'||line[close+mark.length]==='`'))close=line.indexOf(mark,close+1);
        if(close!==-1){result+=line.slice(index,close+mark.length);index=close+mark.length;continue;}
      }
      const br=line[index]==='<' ? /^<br\s*\/?>/i.exec(line.slice(index)) : null;
      if(br){
        let slashes=0;
        for(let previous=index-1;previous>=0&&line[previous]==='\\';previous--)slashes++;
        if(slashes%2===0){result+='\n';index+=br[0].length;continue;}
      }
      result+=line[index++];
    }
    return result;
  });
}

function tableCells(line: string): string[] {
  const cells = [''];
  const trimmed = line.trim();
  const tokens = trimmed.match(/\\[\\|]|[^\\|]+|[\\|]/g) ?? [];
  for (const token of tokens) {
    if (token === '|') cells.push('');
    else cells[cells.length - 1] += token === '\\|' ? '|' : token;
  }
  if (tokens[0] === '|') cells.shift();
  if (tokens.at(-1) === '|') cells.pop();
  return cells.map(cell => cell.trim());
}

function tableHeader(line: string, separator: string | undefined) {
  if (!separator?.includes('|') || !line.includes('|') || /^ {4}|^\t|^ {0,3}>/.test(line)) return;
  const headings = tableCells(line);
  const markers = tableCells(separator);
  if (headings.length < 2 || headings.length > 50 || headings.length !== markers.length
    || !markers.every(marker => /^:?-{3,}:?$/.test(marker))) return;
  return { headings, alignments: markers.map(marker => marker.endsWith(':') ? marker.startsWith(':') ? 'center' : 'right' : 'left') };
}

export function resultTable(lines: string[], index: number) {
  const header = tableHeader(lines[index], lines[index + 1]);
  if (!header) return;
  const rows: string[][] = [];
  let end = index + 2;
  for (; end < lines.length; end++) {
    const line = lines[end];
    if (!line.includes('|') || /^ {0,3}(?:`{3,}|~{3,}|>|#{1,6}\s)/.test(line) || tableHeader(line, lines[end + 1])) break;
    const cells = tableCells(line);
    if (cells.length > header.headings.length) return;
    rows.push(cells);
  }
  if (rows.length) return { ...header, rows, end };
}

export function resultTableSpans(text: string) {
  const starts = lineOffsets(text);
  const spans: { start: number; rowsStart: number; end: number; header: string; widths: string[] }[] = [];
  let nextTable = 0;
  proseLines(text, (line, index, lines) => {
    const table = index >= nextTable ? resultTable(lines, index) : undefined;
    if (table) {
      const start = starts[index], rowsStart = starts[index + 2];
      spans.push({ start, rowsStart, end: starts[table.end] ?? text.length, header: text.slice(start, rowsStart),
        widths: tableColumnWidths(table.headings, table.rows) });
      nextTable = table.end;
    }
    return line;
  });
  return spans;
}

export function lineOffsets(text: string): number[] {
  return [0, ...Array.from(text.matchAll(/\n/g), match => match.index + 1)];
}

export function tableColumnWidths(headings: string[], rows: string[][]): string[] {
  const displayWidth = (cell: string) => inline(cell).reduce((width, node) => {
    for (const char of node.text) width += char.codePointAt(0)! > 0x7f ? 2 : 1;
    return width;
  }, 0);
  const weights = headings.map((heading, index) => {
    let widest = displayWidth(heading);
    for (const row of rows) widest = Math.max(widest, displayWidth(row[index] ?? ''));
    // Cap outliers and dampen the difference so short headers still have breathing room.
    return Math.sqrt(Math.max(8, Math.min(widest, 120)));
  });
  const total = weights.reduce((sum, weight) => sum + weight, 0);
  const available = 100 - weights.length;
  let cumulative = 0, assigned = 0;
  return weights.map(weight => {
    cumulative += weight;
    const end = Math.round(cumulative / total * available);
    const width = 1 + end - assigned;
    assigned = end;
    return `${width}%`;
  });
}

export function resultCardWidth(text: string): 'compact' | 'default' | 'fill' {
  let wide = false, hasCode = false, proseCount = 0;
  proseLines(text, (line, index, lines) => {
    if (line.trim()) proseCount++;
    wide ||= !!tableHeader(line, lines[index + 1]);
    return line;
  }, line => {
    hasCode = true;
    wide ||= line.replaceAll('\t', '    ').length > 88;
    return line;
  });
  if (wide) return 'fill';
  return !hasCode && text.trim().length <= 220 && proseCount <= 4 ? 'compact' : 'default';
}
const safeLink=(href:string):boolean=>{try {const url=new URL(href);return ['http:','https:'].includes(url.protocol)&&!url.username&&!url.password;}catch{return false;}};
export function safeMarkdown(text:string):string {
  // Neutralize platform tags and images even in code: not every client supports
  // the same fence syntax. Retain > so ordinary blockquotes can still render.
  return displayBreaks(text).split('\n').map(line=>{
    const definition=/^ {0,3}\[([^\]]+)\]:\s*(?:<([^>]*)>|(\S+))(?:\s+.*)?$/.exec(line);
    if(definition&&!safeLink(definition[2]??definition[3]))line=definition[1];
    return line.replace(/!\[([^\]\n]*)\](?:\([^\n)]*\)|\[[^\]\n]*\])?/g,'[image: $1]')
      .replace(/\[([^\]\n]+)\]\(([^\n)]*)\)/g,(whole,label:string,href:string)=>safeLink(href)?whole:label)
      .replace(/&/g,'&amp;').replace(/</g,'&lt;');
  }).join('\n');
}
/** JSON 1.0 cards lack headings, blockquotes and Markdown tables. */
export function cardMarkdown(text:string):string {
  let table=false;
  const adapted=proseLines(text,(line,index,lines)=>{
    const separator=/^\s*\|?\s*:?-{3,}:?\s*(?:\|\s*:?-{3,}:?\s*)*\|?\s*$/.test(lines[index+1]??'');
    const starts=line.includes('|')&&separator;
    if(starts||table&&line.includes('|')){
      const prefix=table?'':'```text\n';table=true;
      const next=lines[index+1]??'';
      if(!next.includes('|')||/^ {0,3}(`{3,}|~{3,})/.test(next)){table=false;return prefix+line+'\n```';}
      return prefix+line;
    }
    const prefix=table?'```\n':'';table=false;
    return prefix+line.replace(/^ {0,3}#{1,6}[ \t]+(.+?)\s*$/,(_match,title:string)=>`**${title.replace(/[ \t]+#+[ \t]*$/,'')}**`).replace(/^ {0,3}>\s?/,'│ ');
  });
  return safeMarkdown(balanceFences(adapted));
}
/** Card 2.0 keeps native inline code; normalize only prose headings. */
export function resultMarkdown(text:string):string {
  return safeMarkdown(balanceFences(proseLines(text,line=>line
    .replace(/^ {0,3}#{1,6}[ \t]+(.+?)\s*$/,(_match,title:string)=>`**${title.replace(/[ \t]+#+[ \t]*$/,'')}**`)
    .replace(/^(Base|Head|结论|PR 概览|具体问题|验证要点|已核对的要点|覆盖限制|覆盖与验证|剩余风险|读取覆盖|审查版本)([：:])\s*/i,'**$1$2** '))));
}
export function richPost(text: string, initiallyFenced: boolean|string = false): object {
  const framed=(initiallyFenced?(typeof initiallyFenced==='string'?initiallyFenced:'```')+'\n':'')+text;
  const balanced=balanceFences(framed);
  return {zh_cn:{title:'',content:[[{tag:'md',text:safeMarkdown(balanced)}]]}};
}
/** Bound serialized payload bytes, split at lines first, retain source character order. */
export function splitDisplay(text: string, maxBytes = 12_000): string[] {
  if (!text) return [];
  const result: string[] = []; let chunk = '';
  const fits = (value: string) => Array.from(value).length <= 2000 && Buffer.byteLength(JSON.stringify(richPost(value))) <= maxBytes;
  for (const line of text.match(/[^\n]*\n|[^\n]+$/g) ?? []) {
    if (fits(chunk + line)) { chunk += line; continue; }
    if (chunk) { result.push(chunk); chunk = ''; }
    if (fits(line)) { chunk = line; continue; }
    // An oversized atom is displayed literally in bounded slices; no URL is fetched.
    const atoms=line.match(/!?\[[^\]\n]+\]\([^\n)]*\)|`[^`\n]+`|\*\*[^*\n]+\*\*|[^\s]+|\s+/g)??[line];
    for(const atom of atoms){if(fits(chunk+atom)){chunk+=atom;continue;}if(chunk){result.push(chunk);chunk='';}if(fits(atom)){chunk=atom;continue;}
      for(const char of atom){if(!fits(chunk+char)){result.push(chunk);chunk='';}chunk+=char;}
    }
  }
  if (chunk) result.push(chunk);
  return result;
}
