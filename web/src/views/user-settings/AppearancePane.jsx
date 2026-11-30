import { useState } from 'react';
import { useStore, useStoreEvent } from '../../hooks/useStore.jsx';
import {
  Field, Notice, Section, Select, Switch,
} from '../../components/index.js';
import { useT } from '../../lib/i18n/react.jsx';
import {
  PRESETS, RANGES, resolveScheme, schemeParams,
} from '../../lib/scheme.js';
import { usableTheme } from '../../lib/themes.js';
import { ThemeMarketplaceSection } from './ThemeMarketplaceSection.jsx';

function Knob({
  label, hint, value, min, max, step, format, onChange,
}) {
  return (
    <div className="flex flex-col gap-1.5 py-2.5">
      <div className="flex items-baseline justify-between gap-3">
        <span className="min-w-0 text-sm font-medium">{label}</span>
        <span className="tnum shrink-0 text-sm text-muted">{format(value)}</span>
      </div>
      <input
        type="range"
        aria-label={label}
        min={min}
        max={max}
        step={step}
        value={value}
        onChange={(event) => onChange(Number(event.target.value))}
        className="h-4 w-full cursor-pointer accent-[var(--accent)]"
      />
      {hint ? <span className="text-xs leading-[1.5] text-muted">{hint}</span> : null}
    </div>
  );
}

/// "Build your own": the slider scheme that predates the marketplace. It
/// stays beside the included themes, and like them it pauses while a
/// community theme owns the palette.
function CustomSchemeSection({ locked }) {
  const t = useT();
  const store = useStore();
  const prefs = store.prefs;
  const [, bump] = useState(0);
  const set = (fn) => { fn(); store.savePrefs(); bump((n) => n + 1); };

  const scheme = resolveScheme(prefs.scheme, prefs.theme);
  const custom = scheme.id === 'custom';
  const range = RANGES[scheme.mode];

  const percent = (value) => t('settings.scheme.reading.percent', { value });
  const degrees = (value) => t('settings.scheme.reading.degrees', { value });
  const amount = (value) => t('settings.scheme.reading.amount', { value });

  const toggle = (next) => set(() => {
    if (next) {
      // Start from whatever is on screen, so switching on changes nothing
      // until a slider moves.
      prefs.scheme = schemeParams(scheme);
      prefs.theme = scheme.mode;
    } else {
      const preset = PRESETS.find((entry) => entry.mode === scheme.mode) || PRESETS[0];
      prefs.scheme = preset.id;
      prefs.theme = preset.mode;
    }
  });

  const tune = (patch) => set(() => {
    const next = schemeParams(resolveScheme({ ...schemeParams(scheme), ...patch }, prefs.theme));
    prefs.scheme = next;
    prefs.theme = next.mode;
  });

  return (
    <Section title={t('settings.scheme.title')} description={t('settings.scheme.description')}>
      <div className="divide-y divide-border panel px-3.5 py-1">
        <Switch
          label={t('settings.theme.custom.label')}
          hint={t('settings.theme.custom.description')}
          checked={custom}
          disabled={locked}
          onChange={toggle}
        />
        {custom && !locked ? (
          <>
            <Field label={t('settings.scheme.mode.label')} hint={t('settings.scheme.mode.hint')}>
              <Select
                value={scheme.mode}
                options={[
                  ['dark', t('settings.scheme.mode.dark')],
                  ['light', t('settings.scheme.mode.light')],
                ]}
                onChange={(event) => tune({ mode: event.target.value })}
              />
            </Field>
            <Knob
              label={t('settings.scheme.depth.label')}
              hint={scheme.mode === 'dark' ? t('settings.scheme.depth.hintDark') : t('settings.scheme.depth.hintLight')}
              value={scheme.depth}
              min={range.depth[0]}
              max={range.depth[1]}
              step={0.5}
              format={percent}
              onChange={(depth) => tune({ depth })}
            />
            <Knob
              label={t('settings.scheme.separation.label')}
              hint={t('settings.scheme.separation.hint')}
              value={scheme.step}
              min={range.step[0]}
              max={range.step[1]}
              step={0.1}
              format={percent}
              onChange={(step) => tune({ step })}
            />
            <Knob
              label={t('settings.scheme.tint.label')}
              hint={t('settings.scheme.tint.hint')}
              value={scheme.chroma}
              min={RANGES.chroma[0]}
              max={RANGES.chroma[1]}
              step={0.001}
              format={(value) => (value ? amount(value) : t('settings.scheme.tint.none'))}
              onChange={(chroma) => tune({ chroma })}
            />
            <Knob
              label={t('settings.scheme.greyHue.label')}
              hint={t('settings.scheme.greyHue.hint')}
              value={scheme.hue}
              min={RANGES.hue[0]}
              max={RANGES.hue[1]}
              step={1}
              format={degrees}
              onChange={(hue) => tune({ hue })}
            />
            <Knob
              label={t('settings.scheme.accentHue.label')}
              hint={t('settings.scheme.accentHue.hint')}
              value={scheme.accentHue}
              min={RANGES.hue[0]}
              max={RANGES.hue[1]}
              step={1}
              format={degrees}
              onChange={(accentHue) => tune({ accentHue })}
            />
            <Knob
              label={t('settings.scheme.accentStrength.label')}
              value={scheme.accentChroma}
              min={RANGES.accentChroma[0]}
              max={RANGES.accentChroma[1]}
              step={0.005}
              format={amount}
              onChange={(accentChroma) => tune({ accentChroma })}
            />
          </>
        ) : null}
      </div>
      {custom && locked ? <Notice tone="accent">{t('settings.theme.locked')}</Notice> : null}
    </Section>
  );
}

export function AppearancePane() {
  const store = useStore();
  const prefs = store.prefs;
  // The active card and the lock are read from prefs here, not in the
  // section, so this pane has to repaint when they change.
  useStoreEvent('prefs');

  // A marketplace theme owns the palette while it is on — "on" meaning its
  // CSS is actually on this device and allowed by the network policy. A
  // synced id whose CSS went missing (a fresh install, a wiped browser) or
  // that the policy refuses must not lock the included themes: the honest
  // state is "nothing applied", so they stay clickable.
  const marketThemeOn = Boolean(prefs.marketTheme) && Boolean(usableTheme(prefs.marketTheme));
  // A custom scheme is no included theme, so no card may claim to be active.
  const resolvedId = resolveScheme(prefs.scheme, prefs.theme).id;
  const activeId = PRESETS.some((preset) => preset.id === resolvedId) ? resolvedId : null;

  const choose = (id) => {
    if (marketThemeOn) return;
    const preset = PRESETS.find((entry) => entry.id === id);
    if (preset) {
      // Picking an included theme also clears a stale synced theme id, so a
      // missing-CSS ghost can never linger and lock anything again.
      prefs.scheme = preset.id;
      prefs.theme = preset.mode;
      prefs.marketTheme = null;
      store.savePrefs();
    }
  };

  return (
    <>
      <ThemeMarketplaceSection
        base={PRESETS}
        baseActiveId={activeId}
        baseLocked={marketThemeOn}
        onChooseBase={choose}
      />
      <CustomSchemeSection locked={marketThemeOn} />
    </>
  );
}
