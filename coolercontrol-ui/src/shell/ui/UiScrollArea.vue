<!--
  SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
  SPDX-License-Identifier: GPL-3.0-or-later
-->

<script setup lang="ts">
import { ScrollAreaRoot, ScrollAreaScrollbar, ScrollAreaThumb, ScrollAreaViewport } from 'reka-ui'
import { computed, onMounted, ref } from 'vue'
import { useEventListener, useResizeObserver } from '@vueuse/core'

// `surface` must match the host background so the fades blend: panels sit on
// bg-one, dialogs on bg-two.
const props = withDefaults(defineProps<{ horizontal?: boolean; surface?: 'one' | 'two' }>(), {
    horizontal: false,
    surface: 'one',
})

const scrollbarClasses =
    'flex select-none touch-none py-2 bg-transparent transition-colors duration-[120ms] ' +
    'ease-out data-[orientation=vertical]:w-1.5 data-[orientation=horizontal]:h-1.5 ' +
    'data-[orientation=horizontal]:flex-col'

const thumbClasses =
    "flex-1 bg-text-color-secondary opacity-40 rounded-lg relative before:content-[''] " +
    'before:absolute before:top-1/2 before:left-1/2 before:-translate-x-1/2 ' +
    'before:-translate-y-1/2 before:w-full before:h-full before:min-w-2 before:min-h-[44px]'

const viewportRef = ref<InstanceType<typeof ScrollAreaViewport>>()
const showTopFade = ref(false)
const showBottomFade = ref(false)

const measure = (): void => {
    const el = viewportRef.value?.viewportElement
    if (el == null) return
    showTopFade.value = el.scrollTop > 1
    showBottomFade.value = el.scrollTop + el.clientHeight < el.scrollHeight - 1
}

// The child observer catches content growth, which does not resize the viewport.
useEventListener(() => viewportRef.value?.viewportElement, 'scroll', measure, { passive: true })
useResizeObserver(() => viewportRef.value?.viewportElement, measure)
useResizeObserver(
    () => viewportRef.value?.viewportElement?.firstElementChild as HTMLElement | undefined,
    measure,
)
onMounted(measure)

const viewport = (): HTMLElement | undefined => viewportRef.value?.viewportElement
defineExpose({ viewport })

// Solid near the edge, then a fade across several rows, so the cue reads rather
// than veiling only the last pixel. The bottom fade is taller so a band survives
// above the browser's link status bar, which overlaps the panel's lower edge.
const fadeBase =
    'pointer-events-none absolute inset-x-0 z-[1] transition-opacity duration-150 ease-out'
const fadeStops = (direction: 'top' | 'bottom'): string => {
    const surface = props.surface === 'two' ? '--colors-bg-two' : '--colors-bg-one'
    return (
        `background-image: linear-gradient(to ${direction}, rgb(var(${surface})) 0%, ` +
        `rgb(var(${surface})) 28%, rgb(var(${surface}) / 0.6) 68%, ` +
        `rgb(var(${surface}) / 0) 100%)`
    )
}
const topFadeStyle = computed(() => fadeStops('bottom'))
const bottomFadeStyle = computed(() => fadeStops('top'))
</script>

<template>
    <ScrollAreaRoot class="relative h-full w-full" type="hover" :scroll-hide-delay="100">
        <ScrollAreaViewport ref="viewportRef" class="h-full w-full">
            <slot />
        </ScrollAreaViewport>
        <!-- 1px overhang: fractional viewport heights leave the edge pixel only
             partially covered, letting a hairline of content pass through. -->
        <!-- data-fade: ShellPanel measures these bands to scroll items clear of them. -->
        <div
            data-fade="top"
            class="-top-px h-14"
            :class="[fadeBase, showTopFade ? 'opacity-100' : 'opacity-0']"
            :style="topFadeStyle"
            aria-hidden="true"
        />
        <div
            data-fade="bottom"
            class="-bottom-px h-28"
            :class="[fadeBase, showBottomFade ? 'opacity-100' : 'opacity-0']"
            :style="bottomFadeStyle"
            aria-hidden="true"
        />
        <ScrollAreaScrollbar orientation="vertical" :class="scrollbarClasses">
            <ScrollAreaThumb :class="thumbClasses" />
        </ScrollAreaScrollbar>
        <ScrollAreaScrollbar v-if="horizontal" orientation="horizontal" :class="scrollbarClasses">
            <ScrollAreaThumb :class="thumbClasses" />
        </ScrollAreaScrollbar>
    </ScrollAreaRoot>
</template>
