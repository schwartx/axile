export type RawSession = { reader_epoch: string; session: string; session_proof?: string }
export type RawStream = { id: number; topic: string; symbol: string }
export type RawRecording = { id: string; seq: number; watermark: number; start_us: number | null; state: string; commit_id: string; streams: RawStream[]; symbols?: string[]; symbols_more?: boolean; context?: Record<string, unknown> }
export type RawManifest = { schema_version: 2; account_id: number; execution_id: string; index_generation: string; recordings: RawRecording[] }
export type RawBlockInfo = { id: number; length: number; raw_length: number; sha256: string; first_seq: number; last_seq: number }
export type RawPreview = { capture_seq: number; time_us: number; topic: string; data: Record<string, unknown> }
export type RawCursor = [number, number]
