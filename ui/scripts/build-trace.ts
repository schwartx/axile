import { resolve } from 'node:path'
import { tmpdir } from 'node:os'

const root = resolve(import.meta.dir, '../..')
const target = process.env.TRACE_WASM_TARGET_DIR ?? resolve(tmpdir(), 'axile-trace-' + Bun.hash(root).toString(16))
const version = Bun.spawnSync(['wasm-bindgen', '--version']).stdout.toString().trim()
if (version !== 'wasm-bindgen 0.2.130') throw Error('Install wasm-bindgen-cli 0.2.130 and rustup target add wasm32-unknown-unknown')
const run = (cmd: string[]) => {
  const result = Bun.spawnSync(cmd, { cwd: root, env: {
    ...process.env, CARGO_TARGET_DIR: target, CARGO_INCREMENTAL: '0', RUSTC_WRAPPER: '',
    CARGO_PROFILE_RELEASE_OPT_LEVEL: 's', CARGO_PROFILE_RELEASE_LTO: 'true', CARGO_PROFILE_RELEASE_CODEGEN_UNITS: '1',
  }, stdout: 'inherit', stderr: 'inherit' })
  if (result.exitCode) process.exit(result.exitCode)
}
run(['cargo', 'rustc', '--lib', '--crate-type', 'cdylib', '--manifest-path', 'axile/shared/trace/Cargo.toml', '-p', 'axile-trace-decoder', '--target', 'wasm32-unknown-unknown', '--release', '--locked'])
run(['wasm-bindgen', resolve(target, 'wasm32-unknown-unknown/release/axile_trace_decoder.wasm'), '--target', 'web', '--out-dir', 'ui/src/features/diagnostics/wasm'])
