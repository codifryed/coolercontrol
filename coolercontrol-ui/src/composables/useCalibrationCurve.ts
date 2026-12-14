// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { computed, defineAsyncComponent } from 'vue'
import { useI18n } from 'vue-i18n'
import { useDialog } from '@/shell/dialog'
import { useCalibrationStatusText } from '@/composables/useCalibrationStatusText.ts'
import { useCalibrationStore } from '@/stores/CalibrationStore.ts'
import type { Calibration } from '@/models/Calibration.ts'
import type { UID } from '@/models/Device.ts'

/**
 * A completed calibration does not imply calibrated output: a `Stepped` curve
 * is explicit passthrough, and `no_tachometer` arrives as Stepped with a
 * warning. The dispatcher maps every `Smooth` curve, warnings included, so
 * `mapped` follows `curve_kind` alone and `degraded` covers a sweep that ran
 * without taking effect. Callers render those two differently.
 */
export function useCalibrationCurve(deviceUID: UID, channelName: string) {
    const { t } = useI18n()
    const dialog = useDialog()
    const calibrationStore = useCalibrationStore()
    const { completedStatusText } = useCalibrationStatusText()

    const curveDialog = defineAsyncComponent(
        () => import('@/components/CalibrationCurveDialog.vue'),
    )

    const calibration = computed((): Calibration | undefined => {
        const status = calibrationStore.statusFor(deviceUID, channelName)
        return status?.phase === 'completed' ? status.calibration : undefined
    })

    const mapped = computed(
        () => calibration.value != null && calibration.value.curve_kind === 'Smooth',
    )
    const degraded = computed(() => calibration.value != null && !mapped.value)
    const statusText = computed(() =>
        calibration.value != null ? completedStatusText(calibration.value) : '',
    )

    const openCurve = (): void => {
        dialog.open(curveDialog, {
            props: {
                header: t('components.calibrationCurve.dialogTitle'),
                position: 'center',
                modal: true,
                dismissableMask: true,
                // Full modal height as a flex column, so the chart takes
                // whatever the rest of the dialog leaves over.
                style: {
                    width: '80vw',
                    maxWidth: '60rem',
                    height: '92vh',
                    display: 'flex',
                    flexDirection: 'column',
                },
                breakpoints: { '1199px': '90vw', '767px': '95vw' },
            },
            data: { deviceUID, channelName, calibration: calibration.value },
        })
    }

    return { calibration, mapped, degraded, statusText, openCurve }
}
