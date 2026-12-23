import type { MessageInitShape } from '@bufbuild/protobuf'
import type { FieldSchema, ObjectSchema } from './runtime/quota_pb'

export function packObject(data: object): MessageInitShape<typeof ObjectSchema> {
  const entries = Object.entries(data).filter(([, value]) => value !== undefined)
  return { fields: Object.fromEntries(entries.map(([key, value]) => [key, pack(value)])) }
}

function pack(value: unknown): MessageInitShape<typeof FieldSchema> {
  if (value == null) return {}
  if (typeof value === 'boolean') return { kind: { case: 'flag', value } }
  if (typeof value === 'string') return { kind: { case: 'text', value } }
  if (typeof value === 'number' && Number.isFinite(value)) {
    return Number.isSafeInteger(value)
      ? { kind: { case: 'integer', value: BigInt(value) } }
      : { kind: { case: 'decimal', value } }
  }
  if (Array.isArray(value)) return { kind: { case: 'list', value: { items: value.map(pack) } } }
  if (typeof value === 'object') return { kind: { case: 'object', value: packObject(value) } }
  throw new Error('配置值无效')
}

// runtime.view 会把 oneof 展开，64 位整数以十进制字符串表示。
export type FieldView = {
  flag?: boolean
  text?: string
  integer?: string
  unsigned?: string
  decimal?: number
  list?: { items: FieldView[] }
  object?: ObjectView
}
export type ObjectView = { fields: Record<string, FieldView> }

export function unpackObject(data: ObjectView): Record<string, unknown> {
  return Object.fromEntries(Object.entries(data.fields).map(([key, value]) => [key, unpack(value)]))
}

export function unpack(field: FieldView): unknown {
  if (field.object) return unpackObject(field.object)
  if (field.list) return field.list.items.map(unpack)
  const integer = field.integer ?? field.unsigned
  if (integer !== undefined) return Number.isSafeInteger(Number(integer)) ? Number(integer) : integer
  return field.flag ?? field.text ?? field.decimal ?? null
}
