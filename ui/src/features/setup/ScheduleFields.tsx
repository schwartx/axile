/** 通用排程字段：账户与系统诊断共享快捷、高级、自定义编辑。 */
import { useId, type ReactNode } from 'react'
import { Check } from 'lucide-react'
import { Segmented } from '@/components/ui/Segmented'
import { TimerAdvanced, TimerCustom } from '@/features/setup/TimerAdvanced'
import { DEFAULT_PRESET, PRESETS, cronToExpr, resolveCronList, ruleFromPreset, type ScheduleKind, type NightSchedule, type TimerEditorState } from '@/features/setup/cron'

export function ScheduleFields({ value: v, patch, scheduleKind, nightSchedule, nightControls, rawErr, tabFade = false }: {
  value: TimerEditorState
  patch: (value: Partial<TimerEditorState>) => void
  scheduleKind: ScheduleKind
  nightSchedule?: NightSchedule | null
  nightControls?: ReactNode
  rawErr: string | null
  tabFade?: boolean
}) {
  const panelId = useId()
  const setTab = (tab: 'quick' | 'advanced' | 'custom') => {
    if (tab === 'custom') {
      const rawCron = v.rawCron.trim()
        ? v.rawCron
        : cronToExpr(resolveCronList(scheduleKind, { ...v, supN: 0 }, nightSchedule))
      patch({ timerTab: 'custom', rawCron })
      return
    }
    if (tab === 'advanced') {
      if (v.scheduleRules.length >= 1) {
        patch({
          timerTab: 'advanced',
          selectedRuleId: v.selectedRuleId || v.scheduleRules[0]!.id,
        })
        return
      }
      const rule = ruleFromPreset(scheduleKind, v.presetIds[0] ?? DEFAULT_PRESET[scheduleKind])
      patch({ timerTab: 'advanced', scheduleRules: [rule], selectedRuleId: rule.id })
      return
    }
    patch({ timerTab: 'quick' })
  }

  const togglePreset = (id: string) => {
    if (v.scheduleRules.length >= 2) {
      patch({ presetIds: [id] })
      return
    }
    const rule = ruleFromPreset(scheduleKind, id)
    patch({ presetIds: [id], scheduleRules: [rule], selectedRuleId: rule.id })
  }

  return <>
      <div>
        <Segmented<'quick' | 'advanced' | 'custom'>
          size="sm"
          panelId={panelId}
          ariaLabel="排程方式"
          value={v.timerTab}
          onChange={setTab}
          options={[
            { value: 'quick', label: '快捷' },
            { value: 'advanced', label: '高级' },
            { value: 'custom', label: '自定义' },
          ]}
        />
      </div>

      <div key={tabFade ? v.timerTab : undefined} id={panelId} role="tabpanel" aria-labelledby={`${panelId}-${v.timerTab}`} className={tabFade ? 'panel-fade-in' : undefined}>
        {v.timerTab === 'quick' ? (
          <div>
            <div id={`${panelId}-cadence`} className="mb-2 text-sm font-medium text-ink-1">节奏</div>
            <div role="group" aria-labelledby={`${panelId}-cadence`}
              className="grid auto-rows-fr grid-cols-[repeat(auto-fit,minmax(min(100%,8rem),1fr))] gap-2">
              {PRESETS[scheduleKind].map((p) => {
                const on = v.presetIds.includes(p.id)
                return (
                  <button
                    key={p.id}
                    type="button"
                    aria-pressed={on}
                    onClick={() => togglePreset(p.id)}
                    className="choice-card flex min-h-14 min-w-0 items-center justify-between gap-2 px-3 py-2"
                  >
                    <span className="min-w-0">
                      <span className="block text-sm font-medium text-ink-1">{p.label}</span>
                      {p.sub && <span className="block text-xs text-ink-3">{p.sub}</span>}
                    </span>
                    <Check size={14} aria-hidden="true" className={`shrink-0 text-accent ${on ? '' : 'invisible'}`} />
                  </button>
                )
              })}
            </div>
            {nightControls}
          </div>
        ) : v.timerTab === 'advanced' ? (
          <TimerAdvanced
            market={scheduleKind}
            rules={v.scheduleRules}
            selectedId={v.selectedRuleId}
            onChangeRules={(scheduleRules, selectedRuleId) => patch({ scheduleRules, selectedRuleId })}
          />
        ) : (
          <TimerCustom
            rawCron={v.rawCron}
            rawErr={rawErr}
            onRawCron={(rawCron) => patch({ rawCron })}
          />
        )}
      </div>

  </>
}
