static inline __attribute__((always_inline)) int surcharge(volatile int *cents) {
    return *cents * 3 + 1;
}

__attribute__((noinline)) int fee(int cents) {
    volatile int kept = cents;
    return surcharge(&kept) + 2;
}
