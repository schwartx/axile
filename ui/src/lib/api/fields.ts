import type { MessageInitShape } from '@bufbuild/protobuf'
import type { Field, FieldSchema, Object$, ObjectSchema } from './runtime/quota_pb'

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

export function unpackObject(data: Object$): Record<string, unknown> {
  return Object.fromEntries(Object.entries(data.fields).map(([key, value]) => [key, unpack(value)]))
}

export function unpack({ kind }: Field): unknown {
  switch (kind.case) {
    case 'object': return unpackObject(kind.value)
    case 'list': return kind.value.items.map(unpack)
    case 'integer':
    case 'unsigned': return Number.isSafeInteger(Number(kind.value)) ? Number(kind.value) : String(kind.value)
    default: return kind.value ?? null
  }
}
