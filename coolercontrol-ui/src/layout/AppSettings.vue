<!--
  SPDX-FileCopyrightText: 2024 Guy Boldon, Eren Simsek and contributors
  SPDX-License-Identifier: GPL-3.0-or-later
-->

<script setup lang="ts">
// @ts-ignore
import SvgIcon from '@jamescoyle/vue-icon'
import { mdiCheck, mdiContentCopy, mdiImport, mdiRestart } from '@mdi/js'
import {
    computed,
    inject,
    nextTick,
    onMounted,
    onUnmounted,
    reactive,
    type Ref,
    ref,
    watch,
} from 'vue'
import { useDeviceStore } from '@/stores/DeviceStore.ts'
import { copyText } from '@/shell/clipboard'
import { useSettingsStore } from '@/stores/SettingsStore.ts'
import { useDaemonState } from '@/stores/DaemonState.ts'
import { useSystemActions } from '@/composables/useSystemActions.ts'
import {
    changedRestartSettings,
    restartBaseline,
    revertRestartSettings,
} from '@/shell/settings/pendingRestart.ts'
import { useRoute } from 'vue-router'
import { useShortcutsDialog } from '@/composables/useShortcutsDialog.ts'
import UiSelect from '@/shell/ui/UiSelect.vue'
import UiSettingRow from '@/shell/ui/UiSettingRow.vue'
import UiSettingsCard from '@/shell/ui/UiSettingsCard.vue'
import UiSettingsSection from '@/shell/ui/UiSettingsSection.vue'
import UiLockToggle from '@/shell/ui/UiLockToggle.vue'
import UiRestartHint from '@/shell/ui/UiRestartHint.vue'
import UiNumberInput from '@/shell/ui/UiNumberInput.vue'
import UiInput from '@/shell/ui/UiInput.vue'
import UiButton from '@/shell/ui/UiButton.vue'
import { useToast } from '@/shell/toast'
import {
    BUILT_IN_THEME_MODES,
    CustomThemeSettings,
    defaultCustomTheme,
    getInterfaceFontDisplayName,
    getThemeModeDisplayName,
    InterfaceFont,
    StartupPage,
    ThemeMode,
} from '@/models/UISettings.ts'
import {
    INSTALLED_THEMES,
    probeCompiledSwatch,
    surfaceTintFor,
    swatchFor,
    SYSTEM_THEME_ID,
    THEME_TOKEN_KEYS,
    THEME_TOKEN_VARS,
    type ThemeSwatch,
    type ThemeTokens,
} from '@/shell/themes.ts'
import { decodeThemeCode, encodeThemeCode, type ThemeHexTokens } from '@/shell/themeCode.ts'
import type { UiSelectOption } from '@/shell/ui/UiSelect.vue'
import ThemeSwatchStrip from '@/shell/ui/ThemeSwatchStrip.vue'
import { Color } from '@/models/Device.ts'
import { Emitter, EventType } from 'mitt'
import LanguageSwitcher from '@/components/LanguageSwitcher.vue'
import { useI18n } from 'vue-i18n'
import { screenfull } from 'vue-fullscreen'
import _ from 'lodash'
import CCColorPicker from '@/components/CCColorPicker.vue'
import { useThemeColorsStore } from '@/stores/ThemeColorsStore.ts'
import UiSwitch from '@/shell/ui/UiSwitch.vue'

const deviceStore = useDeviceStore()
const settingsStore = useSettingsStore()
const daemonState = useDaemonState()
const colorStore = useThemeColorsStore()
const { restartNow } = useSystemActions()
const { openShortcutsDialog } = useShortcutsDialog()
const route = useRoute()
const toast = useToast()
const emitter: Emitter<Record<EventType, any>> = inject('emitter')!

interface Props {
    tabNumber?: string
}

const props = defineProps<Props>()

const { t } = useI18n()

// Panel links land on /settings/:tabNumber; scroll the matching section or
// card into view. Numeric values are the legacy tab indexes. A section's first
// card targets the section, so its heading stays in view above it.
const ANCHOR_IDS: Record<string, string> = {
    '0': 'settings-interface',
    interface: 'settings-interface',
    general: 'settings-interface',
    appearance: 'settings-appearance',
    theme: 'settings-theme',
    '2': 'settings-desktop',
    desktop: 'settings-desktop',
    '1': 'settings-daemon',
    daemon: 'settings-daemon',
    startup: 'settings-daemon',
    performance: 'settings-performance',
    devices: 'settings-devices',
    liquidctl: 'settings-liquidctl',
    logging: 'settings-logging',
    backups: 'settings-backups',
}
// Rings the row a search result asked for, then clears itself. Same shape as
// the device highlight in ManageSensorsView: instant scroll to centre, a 2.5s
// ring, and an identity re-check so a second search cannot clear the first.
const HIGHLIGHT_MS = 2500
const highlightId = ref<string | null>(null)

// An unknown param is a row anchor, not a card: it goes straight to
// getElementById. Both scroll instantly. A card lands at the top so its rows
// follow below it; a row lands centred, with context on both sides.
const scrollToSection = (tab: string | undefined): void => {
    const id = ANCHOR_IDS[tab ?? ''] ?? tab
    if (id == null || id === '') return
    const isRow = id.startsWith('setting-')
    nextTick(() => {
        document.getElementById(id)?.scrollIntoView({ block: isRow ? 'center' : 'start' })
        if (!isRow) return
        highlightId.value = id
        setTimeout(() => {
            if (highlightId.value === id) highlightId.value = null
        }, HIGHLIGHT_MS)
    })
}
watch(
    () => route.params.tabNumber,
    (tab) => scrollToSection(tab as string | undefined),
)
onMounted(() => scrollToSection(props.tabNumber))

const isFullScreen = ref(screenfull.isFullscreen)
if (deviceStore.isQtApp()) {
    // @ts-ignore
    const ipc = window.ipc
    isFullScreen.value = await ipc.getIsFullScreen()
    ipc.fullScreenToggled.connect((fullscreen: boolean) => {
        isFullScreen.value = fullscreen
    })
}
const syncFullScreen = async (): Promise<void> => {
    isFullScreen.value = screenfull.isFullscreen
    if (deviceStore.isQtApp()) {
        await deviceStore.sleep(50)
        // @ts-ignore
        const ipc = window.ipc
        isFullScreen.value = await ipc.getIsFullScreen()
    }
}
// Also catches exits not made by the switch, such as Escape.
screenfull.on('change', syncFullScreen)
onUnmounted(() => screenfull.off('change', syncFullScreen))
const toggleFullScreen = async (enable: boolean): Promise<void> => {
    // @ts-ignore - window.ipc is the QWebChannel bridge, present only in the Qt app.
    const ipc = deviceStore.isQtApp() ? window.ipc : undefined
    if (ipc?.setFullScreen != null) {
        // Qt owns the window state and answers via fullScreenToggled. Page fullscreen
        // is tracked apart from F11, so using it here lets the two drift.
        ipc.setFullScreen(enable)
        return
    }
    await screenfull.toggle(document.body)
}

// Preview swatches. Compiled themes are read back from their own class so the
// picker cannot drift from tailwind.config.js; installed themes carry theirs,
// and Custom shows whatever the user has currently picked.
const COMPILED_THEME_CLASSES: Record<string, string> = {
    [ThemeMode.DARK]: 'dark-theme',
    [ThemeMode.LIGHT]: 'light-theme',
    [ThemeMode.HIGH_CONTRAST_DARK]: 'high-contrast-dark',
    [ThemeMode.HIGH_CONTRAST_LIGHT]: 'high-contrast-light',
}
const builtInSwatch = (mode: string): ThemeSwatch => {
    if (mode === ThemeMode.SYSTEM) {
        // Preview what System will actually apply. Falling back to the media query
        // here would advertise our own colors while the desktop's are what land.
        const palette = settingsStore.systemPalette
        if (palette?.tokens != null) {
            return swatchFor({
                id: SYSTEM_THEME_ID,
                name: 'System',
                variant: palette.variant ?? 'dark',
                tokens: palette.tokens,
            })
        }
        const prefersDark =
            palette?.variant != null
                ? palette.variant === 'dark'
                : !window.matchMedia('(prefers-color-scheme: light)').matches
        const swatch = probeCompiledSwatch(prefersDark ? 'dark-theme' : 'light-theme')
        if (palette?.accent != null) {
            swatch[2] = palette.accent
        }
        return swatch
    }
    return probeCompiledSwatch(COMPILED_THEME_CLASSES[mode] ?? 'dark-theme')
}
const customSwatch = (): ThemeSwatch => [
    `rgb(${settingsStore.customTheme.bgOne})`,
    `rgb(${settingsStore.customTheme.bgTwo})`,
    `rgb(${settingsStore.customTheme.accent})`,
    `rgb(${settingsStore.customTheme.textColor})`,
]
const themeSwatches = computed((): Map<string, ThemeSwatch> => {
    const swatches = new Map<string, ThemeSwatch>()
    for (const mode of BUILT_IN_THEME_MODES) swatches.set(mode, builtInSwatch(mode))
    for (const theme of INSTALLED_THEMES) swatches.set(theme.id, swatchFor(theme))
    swatches.set(ThemeMode.CUSTOM, customSwatch())
    return swatches
})

// Use computed to respond to language changes
const themeModeOptions = computed((): UiSelectOption[] => [
    ...BUILT_IN_THEME_MODES.map((mode) => ({
        value: mode as string,
        label: getThemeModeDisplayName(mode),
        group: t('layout.settings.themeGroups.builtIn'),
    })),
    ...INSTALLED_THEMES.map((theme) => ({
        value: theme.id,
        label: theme.name,
        group: t('layout.settings.themeGroups.installed'),
    })),
    {
        value: ThemeMode.CUSTOM as string,
        label: getThemeModeDisplayName(ThemeMode.CUSTOM),
        group: t('layout.settings.themeGroups.custom'),
    },
])
const changeThemeMode = async (value: string | undefined) => {
    if (value == null) {
        return // do not update on unselect
    }

    // Save the original theme mode
    const previousThemeMode = settingsStore.themeMode

    // Update the theme mode in settings store
    settingsStore.themeMode = value

    // Dynamically apply theme changes without page reload
    settingsStore.applyThemeMode()

    // Display success notification
    toast.add({
        severity: 'success',
        summary: t('common.success'),
        detail: t('layout.settings.themeChangeSuccess'),
        life: 2000,
    })

    // Trigger theme change event to notify other components
    window.dispatchEvent(
        new CustomEvent('theme-changed', {
            detail: {
                previousTheme: previousThemeMode,
                currentTheme: value,
            },
        }),
    )
}
const lineThicknessOptions = ref([
    { optionSize: 1, value: 0.5 },
    { optionSize: 2, value: 1.0 },
    { optionSize: 3, value: 1.5 },
    { optionSize: 4, value: 2.0 },
    { optionSize: 6, value: 3.0 },
])
// Enum values are kept for config compatibility; targets remap to the new
// shell sections (AppInfo -> Home, Controls -> Cooling, dashboards -> Monitoring).
const chartLineValue = computed({
    get: () => String(settingsStore.chartLineScale),
    set: (value: string | undefined) => {
        if (value != null) settingsStore.chartLineScale = Number(value)
    },
})
const lineThicknessSelectOptions = computed(() =>
    lineThicknessOptions.value.map((option) => ({
        label: `${option.optionSize}px`,
        value: String(option.value),
        px: option.optionSize,
    })),
)

const startupPageOptions = computed(() => [
    { value: StartupPage.AppInfo, label: t('layout.shell.home') },
    { value: StartupPage.Controls, label: t('layout.shell.cooling') },
    { value: StartupPage.HomeDashboard, label: t('models.startupPage.homeDashboard') },
])
// The custom theme carries the same tokens an installed theme does. One hex
// ref per token, mirrored into the store as `r g b` whenever a picker changes.
const customThemeHex = reactive({ ...defaultCustomTheme }) as Record<keyof ThemeTokens, Color>
for (const key of THEME_TOKEN_KEYS) {
    customThemeHex[key] = colorStore.rgbToHex(settingsStore.customTheme[key])
}

const setCustomColor = (key: keyof ThemeTokens, newHexColor: Color): void => {
    customThemeHex[key] = newHexColor
    settingsStore.customTheme[key] = colorStore.hexToRgbThemeString(newHexColor)
    document.documentElement.style.setProperty(
        THEME_TOKEN_VARS[key],
        settingsStore.customTheme[key],
    )
    if (key === 'bgOne') {
        // A custom theme declares no variant, so the hover tint follows the
        // background: a light one darkens instead of washing out.
        document.documentElement.style.setProperty(
            '--colors-surface-hover',
            surfaceTintFor(settingsStore.customTheme.bgOne),
        )
    }
    colorStore.reLoadThemeColors()
}

// Label keys predate the token names, so they are mapped rather than derived.
const CUSTOM_THEME_ROWS: Array<{ key: keyof ThemeTokens; labelKey: string }> = [
    { key: 'accent', labelKey: 'accent' },
    { key: 'accentGradientTo', labelKey: 'accentGradientTo' },
    { key: 'bgOne', labelKey: 'bgOne' },
    { key: 'bgTwo', labelKey: 'bgTwo' },
    { key: 'borderOne', labelKey: 'border' },
    { key: 'textColor', labelKey: 'text' },
    { key: 'textColorSecondary', labelKey: 'textSecondary' },
    { key: 'success', labelKey: 'success' },
    { key: 'warning', labelKey: 'warning' },
    { key: 'error', labelKey: 'error' },
    { key: 'info', labelKey: 'info' },
]

// Restart-required settings save at once and collect here; the bar restarts
// for all of them together.
const pendingBaseline = restartBaseline(settingsStore.ccSettings)
const pendingRestart = computed(() =>
    changedRestartSettings(pendingBaseline, settingsStore.ccSettings),
)
const restarting = ref(false)
const discardPendingRestart = (): void =>
    revertRestartSettings(pendingBaseline, settingsStore.ccSettings)
// Saves once more first, so a change whose save is still in flight cannot
// race the shutdown. A failed save skips the restart and keeps the bar.
const restartForPending = async (): Promise<void> => {
    restarting.value = true
    try {
        const saved = await deviceStore.daemonClient.saveCCSettings(settingsStore.ccSettings)
        if (!saved) {
            toast.add({
                severity: 'error',
                summary: t('common.error'),
                detail: t('layout.settings.pendingRestartSaveFailed'),
                life: 4000,
            })
            return
        }
        await restartNow()
    } finally {
        restarting.value = false
    }
}

// Boolean views over non-boolean settings for the kit switch.
const frequencyGhz = computed({
    get: () => settingsStore.frequencyPrecision === 1000,
    set: (value: boolean) => (settingsStore.frequencyPrecision = value ? 1000 : 1),
})
// Applied immediately rather than on restart: the switch is the preview.
const interfaceFont = computed({
    get: () => settingsStore.interfaceFont,
    set: (value: InterfaceFont) => {
        settingsStore.interfaceFont = value
        settingsStore.applyInterfaceFont()
    },
})
const interfaceFontOptions = computed<UiSelectOption[]>(() =>
    [InterfaceFont.BUNDLED, InterfaceFont.SYSTEM].map((font) => ({
        label: getInterfaceFontDisplayName(font),
        value: font,
    })),
)

const liquidctlInit = computed({
    get: () => !settingsStore.ccSettings.no_init,
    set: (value: boolean) => (settingsStore.ccSettings.no_init = !value),
})

// The setting can only raise the level, so debug forced by the env var or flag
// shows as on and locks the switch.
const debugLogging = computed({
    get: () => daemonState.debugLoggingForcedBy != null || settingsStore.ccSettings.debug_logging,
    set: (value: boolean) => (settingsStore.ccSettings.debug_logging = value),
})
// A forced switch still needs its usual explanation, so the note is appended.
const debugLoggingDescription = computed((): string => {
    const base = t('layout.settings.tooltips.debugLogging')
    switch (daemonState.debugLoggingForcedBy) {
        case 'env':
            return `${base} ${t('layout.settings.debugLoggingForcedEnv')}`
        case 'flag':
            return `${base} ${t('layout.settings.debugLoggingForcedFlag')}`
        default:
            return base
    }
})

// Bounded daemon settings: the recommended band, and the hard bounds the lock
// toggle opens up to. Outside the band the input colors itself as a warning.
const STARTUP_DELAY_SAFE = { min: 2, max: 20 }
const STARTUP_DELAY_FULL = { min: 0, max: 120 }
const POLL_RATE_SAFE = { min: 1.0, max: 5.0 }
const POLL_RATE_FULL = { min: 0.5, max: 5.0 }

type Band = { min: number; max: number }
const outsideBand = (value: number, band: Band): boolean => value < band.min || value > band.max

// A saved value already outside its band comes up unlocked, so a reload never
// silently pulls it back in.
const startupDelayUnlocked: Ref<boolean> = ref(
    outsideBand(settingsStore.ccSettings.startup_delay, STARTUP_DELAY_SAFE),
)
const pollRateUnlocked: Ref<boolean> = ref(
    outsideBand(settingsStore.ccSettings.poll_rate, POLL_RATE_SAFE),
)
const startupDelayBounds = computed(() =>
    startupDelayUnlocked.value ? STARTUP_DELAY_FULL : STARTUP_DELAY_SAFE,
)
const pollRateBounds = computed(() => (pollRateUnlocked.value ? POLL_RATE_FULL : POLL_RATE_SAFE))

// Re-locking pulls an out-of-band value back in, so the lock and the value
// never disagree. An in-band value is left alone.
watch(startupDelayUnlocked, (unlocked) => {
    if (unlocked) return
    settingsStore.ccSettings.startup_delay = _.clamp(
        settingsStore.ccSettings.startup_delay,
        STARTUP_DELAY_SAFE.min,
        STARTUP_DELAY_SAFE.max,
    )
})
watch(pollRateUnlocked, (unlocked) => {
    if (unlocked) return
    settingsStore.ccSettings.poll_rate = _.clamp(
        settingsStore.ccSettings.poll_rate,
        POLL_RATE_SAFE.min,
        POLL_RATE_SAFE.max,
    )
})

// This interface is used for exporting/importing custom HEX color themes
// We transition to and from the CustomThemeSettings interface which contains
// a 'R G B' string value.
interface CustomColorTheme extends CustomThemeSettings {}
class CustomColorTheme {
    static fromCustomThemeSettings(customThemeSettings: CustomThemeSettings): CustomColorTheme {
        const customColorTheme = new CustomColorTheme()
        for (const key of THEME_TOKEN_KEYS) {
            customColorTheme[key] = colorStore.rgbToHex(customThemeSettings[key])
        }
        return customColorTheme
    }

    static fromJson(jsonObj: any): CustomColorTheme {
        if (CustomColorTheme.isCustomThemeSettings(jsonObj)) {
            return CustomColorTheme.fromCustomThemeSettings(jsonObj)
        }
        throw new Error('Invalid JSON object for CustomColorTheme')
    }

    static isCustomThemeSettings(jsonObj: any): jsonObj is CustomThemeSettings {
        const valid = (value: any): boolean =>
            typeof value === 'string' && colorStore.isValidHex(value)
        // Exports written before the status colors existed carry only the first
        // six keys; they still import, and the rest fall back to the defaults.
        if (THEME_TOKEN_KEYS.slice(0, 6).some((key) => !valid(jsonObj[key]))) return false
        for (const key of THEME_TOKEN_KEYS) {
            if (jsonObj[key] == null) jsonObj[key] = colorStore.rgbToHex(defaultCustomTheme[key])
        }
        return THEME_TOKEN_KEYS.every((key) => valid(jsonObj[key]))
    }

    applyCustomColorTheme(): void {
        for (const key of THEME_TOKEN_KEYS) {
            setCustomColor(key, this[key])
        }
    }
}
/** The custom theme as hex, which is what the codec speaks. */
const customThemeAsHex = (theme: CustomThemeSettings): ThemeHexTokens =>
    Object.fromEntries(
        THEME_TOKEN_KEYS.map((key) => [key, colorStore.rgbToHex(theme[key])]),
    ) as ThemeHexTokens

/** A decoded code over the defaults, since a cct1 code omits the newer tokens. */
const themeFromCode = (input: string): CustomColorTheme | null => {
    const decoded = decodeThemeCode(input)
    if (decoded == null) return null
    const theme = CustomColorTheme.fromCustomThemeSettings(defaultCustomTheme)
    for (const key of THEME_TOKEN_KEYS) {
        const value = decoded[key]
        if (value != null) theme[key] = value
    }
    return theme
}

const themeCode = computed((): string =>
    encodeThemeCode(customThemeAsHex(settingsStore.customTheme)),
)

const pasteCodeInput: Ref<string> = ref('')
const justCopied: Ref<boolean> = ref(false)

const copyThemeCode = async (): Promise<void> => {
    if (!(await copyText(themeCode.value))) {
        console.error('Clipboard write failed')
        toast.add({
            severity: 'error',
            summary: t('common.error'),
            detail: t('layout.settings.customTheme.invalidThemeCode'),
            life: 3000,
        })
        return
    }
    justCopied.value = true
    setTimeout(() => (justCopied.value = false), 1500)
    toast.add({
        severity: 'success',
        summary: t('common.success'),
        detail: t('layout.settings.customTheme.themeCodeCopied'),
        life: 2000,
    })
}

const applyPastedThemeCode = (): void => {
    const decoded = themeFromCode(pasteCodeInput.value)
    if (decoded == null) {
        toast.add({
            severity: 'error',
            summary: t('common.error'),
            detail: t('layout.settings.customTheme.invalidThemeCode'),
            life: 3000,
        })
        return
    }
    decoded.applyCustomColorTheme()
    pasteCodeInput.value = ''
    toast.add({
        severity: 'success',
        summary: t('common.success'),
        detail: t('layout.settings.customTheme.themeApplied'),
        life: 2000,
    })
}

// DEPRECATED: JSON theme files are no longer offered in the UI. Theme codes are
// the way to share a custom theme now. The implementation below stays for one
// release so the removal is a single clean delete, and is referenced once at the
// end of this block only to keep it compiling.
const downloadThemeFileName = 'coolercontrol-color-theme.json'
const downloadThemeHref = computed((): string => {
    const customColorTheme = CustomColorTheme.fromCustomThemeSettings(settingsStore.customTheme)
    const blob = new Blob([JSON.stringify(customColorTheme)], { type: 'application/json' })
    return URL.createObjectURL(blob)
})
const downloadThemeDatasetURL = computed((): string => {
    return ['application/json', downloadThemeFileName, downloadThemeHref].join(':')
})
const createJsonUploader = (): void => {
    const inputFileElement = document.createElement('input')
    inputFileElement.setAttribute('type', 'file')
    inputFileElement.setAttribute('accept', '.json')
    inputFileElement.onchange = function () {
        getUploadedJson(this)
    }
    document.body.appendChild(inputFileElement)
    inputFileElement.click()
    inputFileElement.remove()
}
const getUploadedJson = (fileInput: any) => {
    const files = fileInput.files
    if (files.length <= 0) return
    const file = files[0]
    if (file.size > 1024) {
        console.error('JSON File too large for single Color Theme')
        return
    }
    file.text().then(function (text: string) {
        console.log('text', text)
        const result = JSON.parse(text)
        const customThemeSettings = CustomColorTheme.fromJson(result)
        customThemeSettings.applyCustomColorTheme()
        // const formatted = JSON.stringify(result, null, 2)
        // console.log('result', formatted)
    })
}
// End of the deprecated JSON theme file support. Delete this block together with
// the now-unused customTheme.export/import and tooltips.*ThemeFile strings.
void { downloadThemeHref, downloadThemeDatasetURL, createJsonUploader }

onMounted(() => {
    // Listen for language change events
    window.addEventListener('language-changed', () => {
        // When language changes, the computed property will automatically update, no need to manually assign value
        // themeModeOptions.value = [...] - this line would cause an error

        // Trigger theme options recalculation
        window.dispatchEvent(new CustomEvent('theme-options-updated'))
    })
})

// Remove event listeners when component is unmounted
onUnmounted(() => {
    window.removeEventListener('language-changed', () => {
        // Cleanup code
    })
})
</script>

<template>
    <div class="flex h-full flex-col">
        <!-- scroll-pt keeps the page padding above a card scrolled to the top. -->
        <div class="min-h-0 flex-1 scroll-pt-4 overflow-y-auto p-4">
            <h1 class="pb-3 text-xl font-semibold text-text-color">
                {{ t('layout.settings.title') }}
            </h1>
            <!-- One column, two levels: scope headings over one card per group. Row
             descriptions are the old tooltip strings, shown here only. -->
            <div class="flex max-w-4xl flex-col gap-10 pb-8">
                <UiSettingsSection
                    id="settings-interface"
                    :title="t('layout.settings.scopes.interface')"
                    :description="t('layout.settings.scopes.interfaceDescription')"
                >
                    <UiSettingsCard id="settings-general" :title="t('layout.settings.general')">
                        <UiSettingRow
                            id="setting-introduction"
                            :highlighted="highlightId === 'setting-introduction'"
                        >
                            <template #label>{{ t('layout.settings.introduction') }}</template>
                            <UiButton class="w-full" @click="emitter.emit('start-tour')">{{
                                t('layout.settings.startTour')
                            }}</UiButton>
                        </UiSettingRow>
                        <UiSettingRow
                            id="setting-shortcuts"
                            :highlighted="highlightId === 'setting-shortcuts'"
                            :label="t('views.shortcuts.shortcuts')"
                        >
                            <UiButton
                                variant="outline"
                                class="w-full"
                                @click="openShortcutsDialog()"
                                >{{ t('views.shortcuts.shortcuts') }}</UiButton
                            >
                        </UiSettingRow>
                        <UiSettingRow
                            id="setting-startup-page"
                            :highlighted="highlightId === 'setting-startup-page'"
                            :label="t('layout.settings.startupPage')"
                            :description="t('layout.settings.tooltips.startupPage')"
                        >
                            <UiSelect
                                v-model="settingsStore.startupPage"
                                :options="startupPageOptions"
                                class="w-full"
                            />
                        </UiSettingRow>
                        <UiSettingRow
                            id="setting-language"
                            :highlighted="highlightId === 'setting-language'"
                        >
                            <template #label>{{ t('layout.settings.language') }}</template>
                            <LanguageSwitcher />
                        </UiSettingRow>
                        <UiSettingRow
                            id="setting-full-screen"
                            :highlighted="highlightId === 'setting-full-screen'"
                            :label="t('layout.settings.fullScreen')"
                            :description="t('layout.settings.tooltips.fullScreen')"
                        >
                            <UiSwitch
                                v-model="isFullScreen"
                                :disabled="!screenfull.isEnabled"
                                @update:model-value="toggleFullScreen"
                            />
                        </UiSettingRow>
                    </UiSettingsCard>
                    <UiSettingsCard
                        id="settings-appearance"
                        :title="t('layout.settings.appearance')"
                    >
                        <UiSettingRow
                            id="setting-theme-style"
                            :highlighted="highlightId === 'setting-theme-style'"
                        >
                            <template #label>{{ t('layout.settings.themeStyle') }}</template>
                            <UiSelect
                                :model-value="settingsStore.themeMode"
                                :options="themeModeOptions"
                                class="w-full"
                                @update:model-value="changeThemeMode"
                            >
                                <template #value="{ option }">
                                    <span class="flex items-center gap-2 truncate">
                                        <ThemeSwatchStrip
                                            :colors="themeSwatches.get(option.value)"
                                        />
                                        {{ option.label }}
                                    </span>
                                </template>
                                <template #option="{ option }">
                                    <span class="flex items-center gap-2">
                                        <ThemeSwatchStrip
                                            :colors="themeSwatches.get(option.value)"
                                        />
                                        {{ option.label }}
                                    </span>
                                </template>
                            </UiSelect>
                        </UiSettingRow>
                        <UiSettingRow
                            id="setting-dashboard-line-size"
                            :highlighted="highlightId === 'setting-dashboard-line-size'"
                            :label="t('layout.settings.dashboardLineSize')"
                            :description="t('layout.settings.tooltips.lineThickness')"
                        >
                            <UiSelect
                                v-model="chartLineValue"
                                :options="lineThicknessSelectOptions"
                                class="w-full"
                            >
                                <template #option="{ option }">
                                    <span class="flex w-full items-center gap-3">
                                        <span
                                            class="block w-16 rounded bg-text-color"
                                            :style="{
                                                height: `${(option as any).px}px`,
                                            }"
                                        />
                                        {{ option.label }}
                                    </span>
                                </template>
                            </UiSelect>
                        </UiSettingRow>
                        <UiSettingRow
                            id="setting-time-format"
                            :highlighted="highlightId === 'setting-time-format'"
                            :label="t('layout.settings.timeFormat')"
                            :description="t('layout.settings.tooltips.timeFormat')"
                        >
                            <span class="inline-flex items-center justify-center gap-2">
                                <span>{{ t('layout.settings.time12h') }}</span>
                                <UiSwitch v-model="settingsStore.time24" two-sided />
                                <span>{{ t('layout.settings.time24h') }}</span>
                            </span>
                        </UiSettingRow>
                        <UiSettingRow
                            id="setting-frequency-precision"
                            :highlighted="highlightId === 'setting-frequency-precision'"
                            :label="t('layout.settings.frequencyPrecision')"
                            :description="t('layout.settings.tooltips.frequencyPrecision')"
                        >
                            <span class="inline-flex items-center justify-center gap-2">
                                <span>{{ t('common.mhzAbbr') }}</span>
                                <UiSwitch v-model="frequencyGhz" two-sided />
                                <span>{{ t('common.ghzAbbr') }}</span>
                            </span>
                        </UiSettingRow>
                        <UiSettingRow
                            id="setting-eye-candy"
                            :highlighted="highlightId === 'setting-eye-candy'"
                            :label="t('layout.settings.eyeCandy')"
                            :description="t('layout.settings.tooltips.eyeCandy')"
                        >
                            <UiSwitch v-model="settingsStore.eyeCandy" />
                        </UiSettingRow>
                        <UiSettingRow
                            id="setting-rail-to-collapse"
                            :highlighted="highlightId === 'setting-rail-to-collapse'"
                            :label="t('layout.settings.railToCollapse')"
                            :description="t('layout.settings.tooltips.railToCollapse')"
                        >
                            <UiSwitch v-model="settingsStore.hideMenuCollapseIcon" />
                        </UiSettingRow>
                        <UiSettingRow
                            id="setting-interface-font"
                            :highlighted="highlightId === 'setting-interface-font'"
                            :label="t('layout.settings.interfaceFont')"
                            :description="t('layout.settings.tooltips.interfaceFont')"
                        >
                            <UiSelect
                                v-model="interfaceFont"
                                :options="interfaceFontOptions"
                                class="w-44"
                            />
                        </UiSettingRow>
                    </UiSettingsCard>
                    <UiSettingsCard
                        id="settings-theme"
                        v-if="settingsStore.themeMode === ThemeMode.CUSTOM"
                        :title="t('layout.settings.customTheme.title')"
                    >
                        <UiSettingRow
                            v-for="row in CUSTOM_THEME_ROWS"
                            :id="`setting-theme-${row.key}`"
                            :key="row.key"
                            :label="t(`layout.settings.customTheme.${row.labelKey}`)"
                        >
                            <div class="w-full h-full content-center flex justify-center">
                                <div :class="row.key === 'bgTwo' ? 'rounded-lg bg-bg-one' : ''">
                                    <c-c-color-picker
                                        v-model="customThemeHex[row.key]"
                                        color-format="hex"
                                        :default-color="
                                            colorStore.rgbToHex(defaultCustomTheme[row.key])
                                        "
                                        @update:model-value="setCustomColor(row.key, $event)"
                                    />
                                </div>
                            </div>
                        </UiSettingRow>
                        <UiSettingRow
                            id="setting-theme-copy-code"
                            :label="t('layout.settings.customTheme.copyCode')"
                            :description="t('layout.settings.tooltips.copyThemeCode')"
                        >
                            <div class="flex w-72 max-w-full items-center gap-2">
                                <UiInput
                                    :model-value="themeCode"
                                    readonly
                                    class="flex-1 font-mono text-xs"
                                    @focus="($event.target as HTMLInputElement).select()"
                                />
                                <UiButton size="icon" @click="copyThemeCode">
                                    <svg-icon
                                        class="shrink-0 outline-0"
                                        type="mdi"
                                        :path="justCopied ? mdiCheck : mdiContentCopy"
                                        :size="deviceStore.getREMSize(1.25)"
                                    />
                                </UiButton>
                            </div>
                        </UiSettingRow>
                        <UiSettingRow
                            id="setting-theme-paste-code"
                            :label="t('layout.settings.customTheme.pasteCode')"
                            :description="t('layout.settings.tooltips.pasteThemeCode')"
                        >
                            <div class="flex w-72 max-w-full items-center gap-2">
                                <UiInput
                                    v-model="pasteCodeInput"
                                    class="flex-1 font-mono text-xs"
                                    placeholder="cct1:..."
                                    @keyup.enter="applyPastedThemeCode"
                                />
                                <UiButton
                                    size="icon"
                                    :disabled="pasteCodeInput.trim().length === 0"
                                    @click="applyPastedThemeCode"
                                >
                                    <svg-icon
                                        class="shrink-0 outline-0"
                                        type="mdi"
                                        :path="mdiImport"
                                        :size="deviceStore.getREMSize(1.5)"
                                    />
                                </UiButton>
                            </div>
                        </UiSettingRow>
                    </UiSettingsCard>
                    <UiSettingsCard
                        id="settings-desktop"
                        v-if="deviceStore.isQtApp()"
                        :title="t('layout.settings.desktop')"
                    >
                        <UiSettingRow
                            id="setting-start-in-tray"
                            :highlighted="highlightId === 'setting-start-in-tray'"
                            :label="t('layout.settings.startInTray')"
                            :description="t('layout.settings.tooltips.startInTray')"
                        >
                            <UiSwitch v-model="settingsStore.startInSystemTray" />
                        </UiSettingRow>
                        <UiSettingRow
                            id="setting-close-to-tray"
                            :highlighted="highlightId === 'setting-close-to-tray'"
                            :label="t('layout.settings.closeToTray')"
                            :description="t('layout.settings.tooltips.closeToTray')"
                        >
                            <UiSwitch v-model="settingsStore.closeToSystemTray" />
                        </UiSettingRow>
                        <UiSettingRow
                            id="setting-zoom"
                            :highlighted="highlightId === 'setting-zoom'"
                            :label="t('layout.settings.zoom')"
                            :description="t('layout.settings.tooltips.zoom')"
                        >
                            <UiNumberInput
                                v-model="settingsStore.uiScale"
                                :min="50"
                                :max="400"
                                :step="10"
                                :suffix="t('common.percentUnit')"
                            />
                        </UiSettingRow>
                        <UiSettingRow
                            id="setting-desktop-startup-delay"
                            :highlighted="highlightId === 'setting-desktop-startup-delay'"
                            :label="t('layout.settings.desktopStartupDelay')"
                            :description="t('layout.settings.tooltips.desktopStartupDelay')"
                        >
                            <UiNumberInput
                                v-model="settingsStore.desktopStartupDelay"
                                :min="0"
                                :max="10"
                                :step="1"
                                :suffix="t('common.secondAbbr')"
                            />
                        </UiSettingRow>
                    </UiSettingsCard>
                </UiSettingsSection>
                <UiSettingsSection
                    id="settings-daemon"
                    :title="t('views.daemon.title')"
                    :description="t('layout.settings.scopes.daemonDescription')"
                >
                    <UiSettingsCard
                        id="settings-startup"
                        :title="t('layout.settings.groups.startup')"
                    >
                        <UiSettingRow
                            id="setting-apply-on-startup"
                            :highlighted="highlightId === 'setting-apply-on-startup'"
                            :label="t('layout.settings.applySettingsOnStartup')"
                            :description="t('layout.settings.tooltips.applySettingsOnStartup')"
                        >
                            <UiSwitch v-model="settingsStore.ccSettings.apply_on_boot" />
                        </UiSettingRow>
                        <UiSettingRow
                            id="setting-device-startup-delay"
                            :highlighted="highlightId === 'setting-device-startup-delay'"
                            :label="t('layout.settings.deviceDelayAtStartup')"
                            :description="t('layout.settings.tooltips.deviceDelayAtStartup')"
                        >
                            <div class="flex items-center gap-1">
                                <UiLockToggle
                                    v-model="startupDelayUnlocked"
                                    v-tooltip.top="
                                        startupDelayUnlocked
                                            ? t('layout.settings.tooltips.lockRange')
                                            : t('layout.settings.tooltips.unlockRange')
                                    "
                                />
                                <UiNumberInput
                                    v-model="settingsStore.ccSettings.startup_delay"
                                    :min="startupDelayBounds.min"
                                    :max="startupDelayBounds.max"
                                    :safe-min="STARTUP_DELAY_SAFE.min"
                                    :safe-max="STARTUP_DELAY_SAFE.max"
                                    :suffix="t('common.secondAbbr')"
                                />
                            </div>
                        </UiSettingRow>
                    </UiSettingsCard>
                    <UiSettingsCard
                        id="settings-performance"
                        :title="t('layout.settings.groups.performance')"
                    >
                        <UiSettingRow
                            id="setting-polling-rate"
                            :highlighted="highlightId === 'setting-polling-rate'"
                            :description="t('layout.settings.tooltips.pollingRate')"
                        >
                            <template #label>
                                {{ t('layout.settings.pollingRate') }}
                                <UiRestartHint />
                            </template>
                            <div class="flex items-center gap-1">
                                <UiLockToggle
                                    v-model="pollRateUnlocked"
                                    v-tooltip.top="
                                        pollRateUnlocked
                                            ? t('layout.settings.tooltips.lockRange')
                                            : t('layout.settings.tooltips.unlockRange')
                                    "
                                />
                                <UiNumberInput
                                    v-model="settingsStore.ccSettings.poll_rate"
                                    :min="pollRateBounds.min"
                                    :max="pollRateBounds.max"
                                    :safe-min="POLL_RATE_SAFE.min"
                                    :safe-max="POLL_RATE_SAFE.max"
                                    :step="0.5"
                                    :suffix="t('common.secondAbbr')"
                                />
                            </div>
                        </UiSettingRow>
                        <UiSettingRow
                            id="setting-compress-api-payload"
                            :highlighted="highlightId === 'setting-compress-api-payload'"
                            :description="t('layout.settings.tooltips.compressApiPayload')"
                        >
                            <template #label>
                                {{ t('layout.settings.compressApiPayload') }}
                                <UiRestartHint />
                            </template>
                            <UiSwitch v-model="settingsStore.ccSettings.compress" />
                        </UiSettingRow>
                    </UiSettingsCard>
                    <UiSettingsCard
                        id="settings-devices"
                        :title="t('layout.settings.groups.devices')"
                    >
                        <UiSettingRow
                            id="setting-sensors-auto-detect"
                            :highlighted="highlightId === 'setting-sensors-auto-detect'"
                            :description="t('layout.settings.tooltips.sensorsAutoDetect')"
                        >
                            <template #label>
                                {{ t('layout.settings.sensorsAutoDetect') }}
                                <UiRestartHint />
                            </template>
                            <UiSwitch v-model="settingsStore.ccSettings.sensors_auto_detect" />
                        </UiSettingRow>
                        <UiSettingRow
                            id="setting-sensors-config"
                            :highlighted="highlightId === 'setting-sensors-config'"
                            :description="t('layout.settings.tooltips.sensorsConfig')"
                        >
                            <template #label>
                                {{ t('layout.settings.sensorsConfig') }}
                                <UiRestartHint />
                            </template>
                            <UiSwitch v-model="settingsStore.ccSettings.sensors_conf_enabled" />
                        </UiSettingRow>
                        <UiSettingRow
                            id="setting-device-listener"
                            :highlighted="highlightId === 'setting-device-listener'"
                            :description="t('layout.settings.tooltips.deviceListener')"
                        >
                            <template #label>
                                {{ t('layout.settings.deviceListener') }}
                                <UiRestartHint />
                            </template>
                            <UiSwitch v-model="settingsStore.ccSettings.device_listener_enabled" />
                        </UiSettingRow>
                        <UiSettingRow
                            id="setting-drive-power-state"
                            :highlighted="highlightId === 'setting-drive-power-state'"
                            :description="t('layout.settings.tooltips.drivePowerState')"
                        >
                            <template #label>
                                {{ t('layout.settings.drivePowerState') }}
                                <UiRestartHint />
                            </template>
                            <UiSwitch v-model="settingsStore.ccSettings.drivetemp_suspend" />
                        </UiSettingRow>
                    </UiSettingsCard>
                    <UiSettingsCard
                        id="settings-liquidctl"
                        :title="t('layout.settings.groups.liquidctl')"
                    >
                        <UiSettingRow
                            id="setting-liquidctl-integration"
                            :highlighted="highlightId === 'setting-liquidctl-integration'"
                            :description="t('layout.settings.tooltips.liquidctlIntegration')"
                        >
                            <template #label>
                                {{ t('layout.settings.liquidctlIntegration') }}
                                <UiRestartHint />
                            </template>
                            <UiSwitch v-model="settingsStore.ccSettings.liquidctl_integration" />
                        </UiSettingRow>
                        <UiSettingRow
                            id="setting-liquidctl-device-init"
                            :highlighted="highlightId === 'setting-liquidctl-device-init'"
                            :label="t('layout.settings.liquidctlDeviceInit')"
                            :description="t('layout.settings.tooltips.liquidctlDeviceInit')"
                        >
                            <UiSwitch
                                v-model="liquidctlInit"
                                :disabled="!settingsStore.ccSettings.liquidctl_integration"
                            />
                        </UiSettingRow>
                        <UiSettingRow
                            id="setting-hide-duplicate-devices"
                            :highlighted="highlightId === 'setting-hide-duplicate-devices'"
                            :description="t('layout.settings.tooltips.hideDuplicateDevices')"
                        >
                            <template #label>
                                {{ t('layout.settings.hideDuplicateDevices') }}
                                <UiRestartHint />
                            </template>
                            <UiSwitch
                                v-model="settingsStore.ccSettings.hide_duplicate_devices"
                                :disabled="!settingsStore.ccSettings.liquidctl_integration"
                            />
                        </UiSettingRow>
                    </UiSettingsCard>
                    <UiSettingsCard
                        id="settings-logging"
                        :title="t('layout.settings.groups.logging')"
                    >
                        <UiSettingRow
                            id="setting-debug-logging"
                            :highlighted="highlightId === 'setting-debug-logging'"
                            :description="debugLoggingDescription"
                        >
                            <template #label>
                                {{ t('layout.settings.debugLogging') }}
                                <UiRestartHint />
                            </template>
                            <UiSwitch
                                v-model="debugLogging"
                                :disabled="daemonState.debugLoggingForcedBy != null"
                            />
                        </UiSettingRow>
                    </UiSettingsCard>
                    <UiSettingsCard
                        id="settings-backups"
                        :title="t('layout.settings.groups.backups')"
                    >
                        <UiSettingRow
                            id="setting-config-backups"
                            :highlighted="highlightId === 'setting-config-backups'"
                            :label="t('layout.settings.configBackups')"
                            :description="t('layout.settings.tooltips.configBackups')"
                        >
                            <UiButton variant="outline" @click="deviceStore.showConfigBackups()">{{
                                t('views.backups.show')
                            }}</UiButton>
                        </UiSettingRow>
                    </UiSettingsCard>
                </UiSettingsSection>
            </div>
        </div>
        <!-- Outside the scroll area, so it stays in view while pending. -->
        <div
            v-if="pendingRestart.length > 0"
            role="status"
            class="border-t border-border-one bg-bg-two px-4 py-3"
        >
            <div class="flex max-w-4xl flex-wrap items-center gap-x-4 gap-y-2">
                <svg-icon
                    type="mdi"
                    :path="mdiRestart"
                    :size="20"
                    class="shrink-0 text-warning"
                    aria-hidden="true"
                />
                <span class="min-w-0 flex-1 text-sm text-text-color">
                    {{ t('layout.settings.pendingRestart', { count: pendingRestart.length }) }}
                </span>
                <UiButton
                    variant="outline"
                    class="shrink-0"
                    :disabled="restarting"
                    @click="discardPendingRestart"
                >
                    {{ t('common.discard') }}
                </UiButton>
                <UiButton class="shrink-0" :disabled="restarting" @click="restartForPending">
                    {{ t('layout.topbar.restartDaemonAndUI') }}
                </UiButton>
            </div>
        </div>
    </div>
</template>

<style scoped lang="scss"></style>

<style lang="scss">
.el-tree-node__content {
    border-radius: 0.5rem;
}

.el-tree-node__expand-icon {
    font-size: 1rem;
    padding-left: 1px !important;
}
</style>
