import { connectionValueError } from '@/components/ui/connectionFieldValue'
import type { BrokerAccountField } from '@/types/api'

/** 判断交易接口账户字段在当前配置下是否可见。 */
export function brokerAccountFieldVisible(
  field: BrokerAccountField,
  config: Record<string, unknown>,
): boolean {
  return !field.visible_when || config[field.visible_when.field] === field.visible_when.equals
}

/** 返回由指定选择字段及选项控制的条件展开字段。 */
export function conditionalRevealFields(
  fields: BrokerAccountField[],
  controllerName: string,
  optionValue?: unknown,
): BrokerAccountField[] {
  return fields.filter((field) => (
    field.visible_when?.field === controllerName
    && (optionValue === undefined || field.visible_when.equals === optionValue)
  ))
}

/** 判断字段是否已归入某个条件展开选择器，避免在主表单中重复渲染。 */
export function isConditionalRevealField(
  fields: BrokerAccountField[],
  field: BrokerAccountField,
): boolean {
  return fields.some((controller) => (
    controller.kind === 'select'
    && controller.presentation === 'conditional_reveal'
    && field.visible_when?.field === controller.name
  ))
}

/** 只保留当前模式可见的交易接口账户配置。 */
export function visibleBrokerAccountConfig(
  fields: BrokerAccountField[],
  config: Record<string, unknown>,
): Record<string, unknown> {
  return Object.fromEntries(
    fields
      .filter((field) => brokerAccountFieldVisible(field, config))
      .map((field) => [field.name, config[field.name]])
      .filter((entry) => entry[1] !== undefined && entry[1] !== null),
  )
}

/** 更新一个字段，并立即移除因条件变化而隐藏的字段。 */
export function updateBrokerAccountConfig(
  fields: BrokerAccountField[],
  config: Record<string, unknown>,
  name: string,
  value: unknown,
): Record<string, unknown> {
  const next = { ...config }
  if (value === undefined || value === null || value === '') delete next[name]
  else next[name] = value
  for (const field of fields) {
    if (!brokerAccountFieldVisible(field, next)) delete next[field.name]
  }
  return next
}

/** 字段失焦、步骤导航与提交前校验都按当前可见的连接字段判断。 */
export function brokerFieldError(field: BrokerAccountField, value: string) {
  const { kind, required, label, placeholder, constraints } = field
  if (kind === 'boolean' || kind === 'select') return null
  return connectionValueError({ kind, required, label, placeholder, constraints, value })
}

export function connectionErrors(
  fields: BrokerAccountField[],
  name: string,
  config: Record<string, unknown>,
): Record<string, string> {
  const errors: Record<string, string> = {}
  const nameError = connectionValueError({ kind: 'text', value: name, required: true, label: '账户名称' })
  if (nameError) errors.name = nameError
  for (const field of fields) {
    if (!brokerAccountFieldVisible(field, config)) continue
    const value = String(config[field.name] ?? field.default ?? '')
    if (field.kind === 'boolean') {
      if (field.required && typeof config[field.name] !== 'boolean') errors[field.name] = `请选择${field.label}`
    } else if (field.kind === 'select') {
      if ((field.required && !value.trim()) || (value && !field.options?.some(option => option.value === value))) {
        errors[field.name] = `请选择${field.label}`
      }
    } else {
      const error = brokerFieldError(field, value)
      if (error) errors[field.name] = error
    }
  }
  return errors
}
