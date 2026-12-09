import * as lark from '@larksuiteoapi/node-sdk';
import { createHash } from 'node:crypto';
import { readFile } from 'node:fs/promises';
import type { Config } from './config.js';
import type { Incoming } from './store.js';
import { SendError, type Sender, type DeliveryRoute } from './engine.js';
import type { Material } from './messages.js';
import type { CardEvent } from './cards.js';
import { plainMessage } from './richtext.js';
import { isFileMaterial, type MaterialReadAdapter } from './materials.js';
import type { PreparedArtifact } from './artifacts.js';
import { admitted } from './access.js';
import { feishuCardUpdateBody, feishuMessageBody, feishuReplyBody } from './feishu-message-body.js';
import { earlierInTopic, topicReplyLimit, type TopicMessage, type TopicReader } from './topic-context.js';

const avatarByteLimit = 2 * 1024 * 1024;
const acceptanceReactions = ['OK', 'THUMBSUP', 'MUSCLE', 'FISTBUMP', 'SMILE', 'WAVE', 'JIAYI'] as const;

function acceptanceReaction(messageId: string): string {
  return acceptanceReactions[createHash('sha256').update(messageId).digest()[0]! % acceptanceReactions.length]!;
}

function avatarSources(value: unknown, domain: Config['feishu']['domain']): URL[] {
  if (typeof value !== 'string' || !URL.canParse(value)) return [];
  const url = new URL(value);
  if (url.protocol !== 'https:' || url.port || url.username || url.password) return [];
  const fileHost = domain === 'lark' ? 'internal-api-lark-file.larksuite.com' : 'internal-api-lark-file.feishu.cn';
  const isCdn = /(?:^|\.)(?:feishucdn\.com|larksuitecdn\.com|larksuitedcn\.com)$/u.test(url.hostname);
  if (!isCdn && url.hostname !== fileHost) return [];
  if (!isCdn || !url.pathname.startsWith('/static-resource/v1/')) return [url];
  // The OpenAPI file host serves the same static resource when a regional CDN is unreachable.
  const file = new URL(url);
  file.hostname = fileHost;
  return [file, url];
}

async function downloadAvatar(sources: URL[]): Promise<Buffer | undefined> {
  for (const source of sources) {
    try {
      const response = await fetch(source, { redirect: 'error', signal: AbortSignal.timeout(3_500) });
      const mime = response.headers.get('content-type')?.split(';')[0];
      if (!response.ok || !mime || !/^image\/(png|jpeg|webp|gif)$/i.test(mime)
        || Number(response.headers.get('content-length')) > avatarByteLimit || !response.body) {
        await response.body?.cancel();
        continue;
      }
      const reader = response.body.getReader();
      const chunks: Uint8Array[] = [];
      let size = 0;
      try {
        for (;;) {
          const { done, value } = await reader.read();
          if (done) break;
          size += value.byteLength;
          if (size > avatarByteLimit) break;
          chunks.push(value);
        }
        if (size > 0 && size <= avatarByteLimit) return Buffer.concat(chunks, size);
      } finally { await reader.cancel().catch(() => {}); }
    } catch { /* Try the next official source. */ }
  }
}

function messageRequestError(error: unknown, fallback: string): SendError {
  const response = (error as { response?: { status?: number; data?: { code?: number } } } | null)?.response;
  const code = response?.data?.code;
  if (response?.status && response.status >= 400 && response.status < 500 && Number.isInteger(code) && code !== 0) {
    return new SendError(false, `feishu_${code}`);
  }
  return new SendError(true, fallback);
}

function resourceFileName(header: unknown): string | undefined {
  if (typeof header !== 'string') return;
  const encoded = /(?:^|;)\s*filename\*=UTF-8'[^']*'([^;]+)/i.exec(header)?.[1];
  if (encoded) {
    try { return decodeURIComponent(encoded.trim()); } catch { /* Try the plain filename. */ }
  }
  const plain = /(?:^|;)\s*filename=(?:"([^"\r\n]*)"|([^;\r\n]+))/i.exec(header);
  return (plain?.[1] ?? plain?.[2])?.trim();
}

export interface FeishuEvent {
  sender?: { sender_type?: string; sender_id?: { open_id?: string }; tenant_key?: string };
  message?: {
    message_id?: string; chat_id?: string; chat_type?: string; message_type?: string;
    thread_id?: string; parent_id?: string; root_id?: string; create_time?: string;
    content?: string; mentions?: { key: string; id?: { open_id?: string } }[];
  };
}

export function normalizeEvent(event: FeishuEvent, config: Config['feishu'], botId: string): Incoming | undefined {
  const m = event.message;
  const senderId = event.sender?.sender_id?.open_id;
  if (event.sender?.sender_type !== 'user' || !senderId || !m?.message_id || !m.chat_id) return;
  if (!admitted(config,senderId,m.chat_id,event.sender?.tenant_key)) return;
  const chatType = m.chat_type === 'p2p' ? 'p2p' : ['group','topic_group'].includes(m.chat_type??'') ? 'group' : undefined;
  if (config.access && !chatType) return;
  const mentioned = m.mentions?.filter(x => x.id?.open_id === botId) ?? [];
  // Standalone resource messages cannot carry an @ mention. Stage them in the
  // sender's scope for a subsequent instruction.
  const standaloneMaterial = m.message_type === 'merge_forward' || m.message_type === 'image' || isFileMaterial(m.message_type ?? '');
  if (m.chat_type !== 'p2p' && config.requireMention && !mentioned.length && !standaloneMaterial) return;
  let text = '';
  const materials: Material[] = [];
  const limitations: string[] = [];
  let content: any;
  try { content = JSON.parse(m.content ?? '{}'); } catch { content = {}; }
  if (!content || typeof content !== 'object' || Array.isArray(content)) content = {};
  if (m.message_type === 'text') text = typeof content.text === 'string' ? content.text : '';
  else if (m.message_type === 'post') {
    const post = content.content ? content : content.zh_cn ?? content.en_us
      ?? Object.values(content).find(value => value && typeof value === 'object' && !Array.isArray(value));
    if (post && typeof post === 'object') {
      text = [post.title, ...(Array.isArray(post.content) ? post.content : []).filter(Array.isArray).map((row: any[]) => row.map(item => {
        if (!item || typeof item !== 'object') return '';
        if (item.tag === 'text' || item.tag === 'md') return typeof item.text === 'string' ? item.text : '';
        if (item.tag === 'a') return `${item.text ?? ''} (${item.href ?? ''})`;
        if (item.tag === 'at') return mentioned.length && (item.user_id === botId || mentioned.some(mention => item.user_id === mention.key))
          ? '' : `[提及 ${item.user_name ?? item.user_id ?? ''}]`;
        const type = item.tag === 'img' ? 'image' : String(item.tag ?? 'unknown').slice(0, 48);
        const resourceKey = type === 'image' ? item.image_key : isFileMaterial(type) ? item.file_key : undefined;
        materials.push({ type, resourceKey: typeof resourceKey === 'string' ? resourceKey.slice(0, 512) : undefined,
          name: typeof item.file_name === 'string' ? item.file_name.slice(0, 256) : undefined,
          limitation: '仅保存资源描述，尚未读取内容' });
        return '';
      }).join(''))].filter(Boolean).join('\n');
    }
    if (Array.isArray(content.files)) {
      const seen = new Set(materials.filter(item => item.type === 'file').map(item => item.resourceKey));
      for (const item of content.files) {
        if (materials.length >= 30) break;
        const key = item?.file_key ?? item?.key;
        if (typeof key !== 'string' || !key || key.length > 512 || seen.has(key)) continue;
        const name = item.file_name ?? item.name;
        seen.add(key);
        materials.push({ type: item.is_folder ? 'folder' : 'file', resourceKey: key,
          name: typeof name === 'string' ? name.slice(0, 256) : undefined });
      }
    }
  } else {
    materials.push({ type: m.message_type ?? 'unknown', resourceKey: typeof content.file_key === 'string' ? content.file_key.slice(0, 512)
      : typeof content.image_key === 'string' ? content.image_key.slice(0, 512) : undefined,
      name: typeof content.file_name === 'string' ? content.file_name.slice(0, 256) : undefined,
      limitation: '当前仅保存资源描述，未下载、解析或展开转发内容' });
    limitations.push('此消息的实际内容尚未读取，不能据占位符推断内容');
    text = '';
  }
  for (const mention of mentioned) text = text.split(mention.key).join('');
  text = text.trim();
  if (!text && !materials.length) {
    text = chatType === 'group' && m.thread_id && mentioned.length
      ? '请根据本话题前文回应最新尚未解答的问题，只提供信息或建议。如果没有明确问题，请简要概括话题。'
      : '/help';
  }
  if (text.length > 16_000) text = '/too-long';
  const chatKey = `${config.appId}:${m.chat_id}`;
  const scopeKey = m.thread_id ? `${chatKey}:thread:${m.thread_id}` : chatKey;
  return { key: `${config.appId}:${m.message_id}`, messageId: m.message_id,
    chatKey, chatId: m.chat_id, senderId, text,
    envelope: { version: 1, type: m.message_type ?? 'unknown', kind: !text && materials.length ? 'material' : 'instruction', scopeKey,
      chatType, ...(mentioned.length ? { mentionedBot: true } : {}),
      tenantKey: event.sender?.tenant_key,
      threadId: m.thread_id, parentId: m.parent_id, rootId: m.root_id,
      sentAt: m.create_time && /^\d+$/.test(m.create_time) ? Number(m.create_time) : undefined,
      materials: materials.slice(0, 30), limitations } };
}

export class FeishuTransport implements Sender {
  updatePolicy(config:Config['feishu']):void {
    if(config.appId!==this.config.appId||config.appSecret!==this.config.appSecret||config.domain!==this.config.domain)throw Error('transport_identity_changed');
    this.config=config;
  }
  private client: lark.Client;
  private ws?: lark.WSClient;
  private avatarUrls: URL[] = [];
  private avatarUpload?: Promise<string | undefined>;
  constructor(private config: Config['feishu'], private log: (event: string, fields?: Record<string, unknown>) => void) {
    // All requests, including token acquisition, have a bounded transport wait.
    lark.defaultHttpInstance.defaults.timeout = 15_000;
    const silent = () => {};
    const logger = { error: silent, warn: silent, info: silent, debug: silent, trace: silent };
    this.client = new lark.Client({ appId: config.appId, appSecret: config.appSecret,
      domain: config.domain === 'lark' ? lark.Domain.Lark : lark.Domain.Feishu, logger });
  }
  async organization(): Promise<{tenantKey:string;name:string}> {
    try {
      const result=await this.client.tenant.v2.tenant.query();
      if (result.code!==0 || !result.data?.tenant?.tenant_key) throw new Error();
      return {tenantKey:result.data.tenant.tenant_key,name:result.data.tenant.name};
    } catch { throw new Error('feishu_organization_unavailable'); }
  }
  async connect(accept: (message: Incoming) => void, cardAction?: (event: CardEvent) => unknown): Promise<void> {
    let identity: any;
    try { identity = await this.client.request({ method: 'GET', url: '/open-apis/bot/v3/info' }); }
    catch { throw new Error('飞书身份查询失败：请检查 App ID、Secret、网络和机器人能力'); }
    const bot = identity?.bot ?? identity?.data?.bot;
    const botId = bot?.open_id;
    if (identity?.code !== 0 || !botId) throw new Error('无法取得飞书 bot 身份，拒绝在身份不明时接收消息');
    this.avatarUrls = avatarSources(bot.avatar_url, this.config.domain);
    const silent = () => {};
    this.ws = new lark.WSClient({ appId: this.config.appId, appSecret: this.config.appSecret,
      domain: this.config.domain === 'lark' ? lark.Domain.Lark : lark.Domain.Feishu,
      handshakeTimeoutMs: 15_000,
      logger: { error: silent, warn: silent, info: silent, debug: silent, trace: silent },
      onReady: () => this.log('feishu_connected'),
      onReconnecting: () => this.log('feishu_reconnecting'),
      onReconnected: () => this.log('feishu_reconnected'),
      onError: () => this.log('feishu_connection_failed'),
    });
    const dispatcher = new lark.EventDispatcher({ logger: { error: silent, warn: silent, info: silent, debug: silent, trace: silent } }).register({
      ...(cardAction?{'card.action.trigger': async (event: CardEvent) => {
        if(!this.config.cards)return {toast:{type:'error',content:'卡片操作已停用'}};
        // Cards additionally verify the operator against the original durable
        // task and its admitted tenant. Some card schemas omit tenant_key.
        if(!event.operator?.open_id || !this.config.access && !admitted(this.config,event.operator.open_id,event.context?.open_chat_id??'')) return {toast:{type:'error',content:'无权操作这项任务'}};
        try {return cardAction(event);} catch {this.log('card_persistence_failed');throw new Error('durable_card_accept_failed');}
      }}:{}),
      'im.message.receive_v1': async event => {
        const message = normalizeEvent(event, this.config, botId);
        if (message) {
          // This callback returns only after the synchronous SQLite commit.
          // Throwing makes the SDK ACK with failure so Feishu can redeliver.
          try { accept(message); }
          catch { this.log('inbound_persistence_failed'); throw new Error('durable_accept_failed'); }
        }
      },
    });
    await this.ws.start({ eventDispatcher: dispatcher });
    if (this.config.cards) void this.taskCardAvatar();
    // The SDK/server can delay its first retry by up to 30 seconds. Allow that
    // retry, but bound both an individual handshake and startup readiness.
    const deadline = Date.now() + 60_000;
    while (Date.now() < deadline) {
      const state = this.ws.getConnectionStatus().state;
      if (state === 'connected') return;
      if (state === 'failed') break;
      await new Promise(r => setTimeout(r, 100));
    }
    const status = this.ws.getConnectionStatus();
    this.log('feishu_startup_timeout', { state: status.state, reconnectAttempts: status.reconnectAttempts });
    this.close();
    throw new Error('飞书长连接未就绪，请检查平台已启用长连接接收事件和应用已发布');
  }
  async send(chatId: string, content: string, uuid: string, route?: DeliveryRoute): Promise<string> {
    return this.createMessage(chatId,'text',JSON.stringify({text:plainMessage(content)}),uuid,route);
  }
  async sendCard(chatId: string, card: object, uuid: string, route?: DeliveryRoute): Promise<string> {
    return this.createMessage(chatId,'interactive',JSON.stringify(card),uuid,route);
  }
  async sendPost(chatId: string, post: object, uuid: string, route?: DeliveryRoute): Promise<string> {
    return this.createMessage(chatId,'post',JSON.stringify(post),uuid,route);
  }
  async react(messageId: string): Promise<string> {
    let response;
    try { response = await this.client.im.messageReaction.create({path:{message_id:messageId},data:{reaction_type:{emoji_type:acceptanceReaction(messageId)}}}); }
    catch { throw new SendError(true, 'reaction_transport_unknown'); }
    if(response.code!==0)throw new SendError(false,`feishu_${response.code}`);
    if(!response.data?.reaction_id)throw new SendError(true,'reaction_missing_receipt');
    return response.data.reaction_id;
  }
  async unreact(messageId: string, reactionId: string): Promise<void> {
    let response;
    try { response=await this.client.im.messageReaction.delete({path:{message_id:messageId,reaction_id:reactionId}}); }
    catch {throw new SendError(true,'reaction_delete_unknown');}
    if(response.code!==0)throw new SendError(false,`feishu_${response.code}`);
  }
  async updateCard(messageId: string, card: object): Promise<void> {
    let response;
    try {response=await this.client.im.message.patch({path:{message_id:messageId},data:feishuCardUpdateBody(JSON.stringify(card))});}
    catch (error) {throw messageRequestError(error,'card_update_unknown');}
    if(response.code!==0)throw new SendError(false,`feishu_${response.code}`);
  }
  async readCard(messageId: string): Promise<string> {
    let response;
    try {response=await this.client.im.message.get({path:{message_id:messageId},params:{card_msg_content_type:'user_card_content'}});}
    catch {throw new SendError(true,'card_read_unknown');}
    if(response.code!==0)throw new SendError(false,`feishu_${response.code}`);
    return response.data?.items?.[0]?.body?.content??'';
  }
  readonly readTopic: TopicReader = async (source, signal, onPage) => {
    const output: TopicMessage[] = [];
    let partial = false;
    let invisible = false;
    const collect = (page: TopicMessage[]) => {
      if (signal.aborted) return;
      output.push(...page);
      onPage?.({ messages: page });
    };
    const project = (item: {
      message_id?: string; chat_id?: string; thread_id?: string; root_id?: string; create_time?: string;
      update_time?: string; msg_type?: string; body?: { content?: string }; deleted?: boolean;
      sender?: { sender_type?: string; sender_name?: string };
    }): TopicMessage => ({
      messageId: item.message_id, chatId: item.chat_id, threadId: item.thread_id, rootId: item.root_id,
      sentAt: Number(item.create_time), editedAt: Number(item.update_time), type: item.msg_type, body: item.body?.content,
      deleted: item.deleted, authorType: item.sender?.sender_type, authorName: item.sender?.sender_name,
    });
    const options = { card_msg_content_type: 'user_card_content', with_sender_name: true };
    const readRoot = async () => {
      if (!source.rootId || source.rootId === source.messageId) return;
      const response = await this.client.im.message.get({ path: { message_id: source.rootId }, params: options });
      if (response.code !== 0) throw Error('topic_root_unavailable');
      const item = response.data?.items?.find(message => message.message_id === source.rootId);
      if (item) collect([project(item)]);
    };
    const readReplies = async () => {
      let token: string | undefined;
      let replies = 0;
      for (let page = 0; page < 2; page++) {
        signal.throwIfAborted();
        const response = await this.client.im.message.list({ params: {
          container_id_type: 'thread', container_id: source.threadId, sort_type: 'ByCreateTimeDesc', page_size: 50, page_token: token, ...options,
        } }).catch((error: unknown) => {
          if (messageRequestError(error, 'topic_replies_unavailable').code !== 'feishu_230073') throw error;
          return { code: 230073, data: undefined };
        });
        if (response.code === 230073) {
          invisible = true;
          onPage?.({ messages: [], invisible });
          return;
        }
        if (response.code !== 0) throw Error('topic_replies_unavailable');
        const items = (response.data?.items ?? []).map(project);
        const preceding = items.filter(item => earlierInTopic(item, source));
        collect(preceding);
        replies += preceding.filter(item => item.messageId !== source.rootId).length;
        if (!response.data?.has_more) return;
        token = response.data.page_token;
        if (replies >= topicReplyLimit || !token) break;
      }
      partial = true;
    };
    signal.throwIfAborted();
    const settled = await Promise.allSettled([readRoot(), readReplies()]);
    if (settled.every(result => result.status === 'rejected')) throw Error('topic_history_unavailable');
    return { messages: output, partial: partial || settled[1].status === 'rejected', ...(invisible ? { invisible } : {}) };
  };
  readonly materials: MaterialReadAdapter = {
    readMessage: async request => {
      const result = await this.client.im.message.get({path:{message_id:request.messageId}});
      if(result.code!==0)throw new Error('material_access_failed');
      const items=result.data?.items??[];
      if(items.some(item=>item.chat_id && item.chat_id!==request.chatId))throw new Error('material_chat_mismatch');
      return items.map(item=>({messageId:item.message_id,parentMessageId:item.upper_message_id,chatId:item.chat_id,type:item.msg_type,body:item.body?.content,
        deleted:item.deleted,sentAt:item.create_time?Number(item.create_time):undefined,author:{id:item.sender?.id}}));
    },
    readResource: async request => {
      const result=await this.client.im.messageResource.get({path:{message_id:request.messageId,file_key:request.fileKey},params:{type:request.kind}});
      const stream=result.getReadableStream(); const chunks:Buffer[]=[];let size=0;
      const timer=setTimeout(()=>stream.destroy(new Error('material_timeout')),Math.max(1,request.deadlineMs-Date.now()));
      try {
        for await(const chunk of stream){const bytes=Buffer.from(chunk);size+=bytes.length;if(size>request.maxBytes)throw new Error('material_bytes_limit');chunks.push(bytes);}
        const contentType:unknown=result.headers?.['content-type'];
        return {bytes:Buffer.concat(chunks),contentType:typeof contentType==='string'?contentType:undefined,
          fileName:resourceFileName(result.headers?.['content-disposition'])};
      }
      catch(error){const code=error instanceof Error&&['material_timeout','material_bytes_limit'].includes(error.message)?error.message:'material_access_failed';throw Object.assign(new Error(code),{bytesRead:size});}
      finally {clearTimeout(timer);stream.destroy();}
    },
  };
  async uploadArtifact(artifact: PreparedArtifact): Promise<string> {
    // Upload exactly the validated frozen bytes; never reopen the user's path.
    try {const result=await this.client.im.file.create({data:{file_type:artifact.platformFileType,file_name:artifact.name,file:artifact.readPayload()}});
      if(!result?.file_key)throw new SendError(true,'artifact_upload_missing_receipt');return result.file_key;
    }catch(e){if(e instanceof SendError)throw e;throw new SendError(true,'artifact_upload_unknown');}
  }
  async uploadImage(artifact: PreparedArtifact): Promise<string> {
    try {
      const result=await this.client.im.image.create({data:{image_type:'message',image:artifact.readPayload()}});
      if(!result?.image_key)throw new SendError(true,'image_upload_missing_receipt');return result.image_key;
    }catch(e){if(e instanceof SendError)throw e;throw new SendError(true,'image_upload_unknown');}
  }
  taskCardAvatar(): Promise<string | undefined> {
    return this.avatarUpload ??= this.uploadTaskCardAvatar();
  }
  private async uploadTaskCardAvatar(): Promise<string | undefined> {
    try {
      const image = await downloadAvatar(this.avatarUrls) ?? await readFile(new URL('../../assets/namo-logo.png', import.meta.url));
      const result = await this.client.im.image.create({ data: { image_type: 'message', image } });
      if (result?.image_key) return result.image_key;
    } catch { /* The card remains available if the branding upload fails. */ }
    this.log('task_card_avatar_unavailable');
  }
  async sendImage(chatId:string,imageKey:string,uuid:string,route:DeliveryRoute):Promise<string>{
    return this.createMessage(chatId,'image',JSON.stringify({image_key:imageKey}),uuid,route);
  }
  async sendArtifact(chatId:string,fileKey:string,uuid:string,route:DeliveryRoute):Promise<string>{
    return this.createMessage(chatId,'file',JSON.stringify({file_key:fileKey}),uuid,route);
  }
  private async createMessage(chatId:string,type:string,content:string,uuid:string,route?:DeliveryRoute):Promise<string> {
    let response: Awaited<ReturnType<typeof this.client.im.message.create>>;
    try {
      response = route ? await this.client.im.message.reply({path:{message_id:route.messageId},data:feishuReplyBody(type,content,uuid,route.thread)}) : await this.client.im.message.create({
        params: { receive_id_type: 'chat_id' },
        data: feishuMessageBody(chatId,type,content,uuid),
      });
    } catch (error) { throw messageRequestError(error, 'feishu_transport_unknown'); }
    if (response.code !== 0) throw new SendError(false, `feishu_${response.code ?? 'rejected'}`);
    if (!response.data?.message_id) throw new SendError(true, 'feishu_missing_receipt');
    return response.data.message_id;
  }
  close(): void { this.ws?.close({ force: true }); }
}
