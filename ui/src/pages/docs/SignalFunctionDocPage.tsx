import { initialSignalDraft } from '@/features/signal/signalData'
import { SIGNAL_NOTIFICATION_EXAMPLE } from '@/features/signal/signalNotificationExample'
import { CodeBlock, DeveloperDoc, RichText, RuleList, SectionTitle } from './DeveloperDoc'

const guides = {
  assets: {
    title: '自定义账户函数',
    intro: '用 `fetch_account(context)` 读取账户资金和持仓，供调仓信号计算使用。',
    rules: [
      '同步函数接收 `SignalAccountContext`。通过 `market` 读取市场，`name` 为可选账户名。测试函数时 `account_id` 为 `None`。',
      '返回字典，包含账户权益 `total_asset`、可用资金 `available_cash` 和计价币种 `currency`。金额必须是有限数值。',
      '持仓列表 `positions` 中，同一标的和方向只能出现一次。可用数量 `available_volume` 不能为负或超过持仓数量 `volume`。',
      '省略 `positions` 或返回 `None` 表示持仓未知。只有确认空仓时才返回空列表 `[]`。',
    ],
    test: '点击「测试函数」核对账户快照。示例仅供试跑，保存前请接入真实数据源。切换到账户函数会清除手动录入的资金与持仓，并关闭跟随目标。',
    code: initialSignalDraft.accountCode.trimEnd(),
  },
  notification: {
    title: '自定义调仓通知函数',
    intro: '用 `notify(context)` 接收调仓计算结果，向自己的通知渠道发送消息。',
    rules: [
      '调仓事件的 `event_type` 是 `signal.calculated`。通过 `account` 读取账户名称和市场。',
      '先检查 `execution["success"]`。计算成功时，从 `targets["current"]` 读取各标的的目标数量，单位见 `quantity_unit`。失败时查看 `execution["error"]`。',
      '示例从服务环境变量 `AXILE_NOTIFY_WEBHOOK` 读取通知地址。请勿将凭据写进代码。',
    ],
    test: '点击「试跑通知」会执行当前草稿。示例在 `is_test` 为真时跳过发送。如果移除这项判断，试跑也可能发送真实消息。',
    code: SIGNAL_NOTIFICATION_EXAMPLE.trimEnd(),
  },
}

export function SignalFunctionDocPage({ section }: { section: keyof typeof guides }) {
  const { title, intro, rules, test, code } = guides[section]
  const markdown = () => [
    '# ' + title, intro, '## 函数契约', rules.map(rule => '- ' + rule).join('\n'),
    '## 可复制示例', '```python\n' + code + '\n```', '## 试跑与保存', test,
  ].join('\n\n')
  return <DeveloperDoc category="账户 / 调仓信号" title={title} intro={<RichText text={intro} />} markdown={markdown}
    sections={[['contract', '函数契约'], ['example', '可复制示例'], ['test', '试跑与保存']]}>
    <SectionTitle id="contract">函数契约</SectionTitle>
    <RuleList items={rules} />
    <SectionTitle id="example">可复制示例</SectionTitle>
    <CodeBlock code={code} />
    <SectionTitle id="test">试跑与保存</SectionTitle>
    <p className="mt-2 text-[15px] leading-7 text-ink-2"><RichText text={test} /></p>
  </DeveloperDoc>
}
