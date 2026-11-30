export const FEISHU_CARD_BODY_LIMIT = 30_000;

export function feishuMessageBody(chatId: string, type: string, content: string, uuid: string) {
  return { receive_id: chatId, msg_type: type, content, uuid };
}

export function feishuReplyBody(type: string, content: string, uuid: string, thread: boolean) {
  return { msg_type: type, content, uuid, reply_in_thread: thread };
}

export function feishuCardUpdateBody(content: string) {
  return { content };
}
