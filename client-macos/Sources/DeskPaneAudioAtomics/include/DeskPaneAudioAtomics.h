#ifndef DESKPANE_AUDIO_ATOMICS_H
#define DESKPANE_AUDIO_ATOMICS_H

#include <stdatomic.h>
#include <stdint.h>

typedef struct {
    _Atomic(uint64_t) value;
} DeskPaneAtomicUInt64;

typedef struct {
    _Atomic(uint32_t) value;
} DeskPaneAtomicUInt32;

static inline void dp_atomic_u64_init(DeskPaneAtomicUInt64 *a, uint64_t v) {
    atomic_init(&a->value, v);
}

static inline uint64_t dp_atomic_u64_load_relaxed(const DeskPaneAtomicUInt64 *a) {
    return atomic_load_explicit(&a->value, memory_order_relaxed);
}

static inline uint64_t dp_atomic_u64_load_acquire(const DeskPaneAtomicUInt64 *a) {
    return atomic_load_explicit(&a->value, memory_order_acquire);
}

static inline void dp_atomic_u64_store_relaxed(DeskPaneAtomicUInt64 *a, uint64_t v) {
    atomic_store_explicit(&a->value, v, memory_order_relaxed);
}

static inline void dp_atomic_u64_store_release(DeskPaneAtomicUInt64 *a, uint64_t v) {
    atomic_store_explicit(&a->value, v, memory_order_release);
}

static inline uint64_t dp_atomic_u64_fetch_add_relaxed(DeskPaneAtomicUInt64 *a, uint64_t delta) {
    return atomic_fetch_add_explicit(&a->value, delta, memory_order_relaxed);
}

static inline void dp_atomic_u32_init(DeskPaneAtomicUInt32 *a, uint32_t v) {
    atomic_init(&a->value, v);
}

static inline uint32_t dp_atomic_u32_load_relaxed(const DeskPaneAtomicUInt32 *a) {
    return atomic_load_explicit(&a->value, memory_order_relaxed);
}

static inline uint32_t dp_atomic_u32_load_acquire(const DeskPaneAtomicUInt32 *a) {
    return atomic_load_explicit(&a->value, memory_order_acquire);
}

static inline void dp_atomic_u32_store_relaxed(DeskPaneAtomicUInt32 *a, uint32_t v) {
    atomic_store_explicit(&a->value, v, memory_order_relaxed);
}

static inline void dp_atomic_u32_store_release(DeskPaneAtomicUInt32 *a, uint32_t v) {
    atomic_store_explicit(&a->value, v, memory_order_release);
}

#endif /* DESKPANE_AUDIO_ATOMICS_H */
