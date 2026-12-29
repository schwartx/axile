/** 精简已知持仓提示，其余错误原样回放；原始详情始终保留。 */
export interface FailureReason {
  human: string
  raw: string
}
export function describeFailureText(text: string, targetMismatchLabel?: string): FailureReason {
  return {
    human: text.replace(/^目标未完成: 当前持仓=([^，\r\n]+)，目标持仓=([^，\r\n]+)$/, targetMismatchLabel ?? '持仓未达目标：$1 / $2'),
    raw: text,
  }
}

// 行情测试和历史执行回执只有错误文本。仅补充排查提示，64 也可能有其他认证原因。
export function ctpMarketLoginHint(message: string) {
  return /^CTP 行情登录失败 64(?:\s|$)/.test(message)
    ? '请核对行情前置（MD）的地址和端口，确认没有填成交易前置（TD）。'
    : null
}
