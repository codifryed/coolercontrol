<!--
  SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
  SPDX-License-Identifier: GPL-3.0-or-later
-->

<script setup lang="ts">
// The heading sits outside the cards so it never reads as one more row.
withDefaults(defineProps<{ title: string; description?: string }>(), { description: '' })
</script>

<template>
    <section class="flex flex-col gap-4">
        <div class="flex flex-col gap-1">
            <h2 class="text-lg font-semibold text-text-color">{{ title }}</h2>
            <p v-if="description" class="text-sm text-text-color-secondary">
                {{ description }}
            </p>
        </div>
        <slot />
    </section>
</template>
