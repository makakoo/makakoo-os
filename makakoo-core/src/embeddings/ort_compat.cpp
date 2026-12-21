// The Linux ORT 1.22 CPU archives were compiled against newer glibc and
// libstdc++ headers than Ubuntu 20.04 ships. Keep these fallbacks private
// to the executable; never interpose on libc or libstdc++ in shared libraries.
#include <features.h>
#include <new>
#include <string>

#pragma GCC visibility push(hidden)
#if !__GLIBC_PREREQ(2, 32)
// Without glibc's fast path, always use thread-safe reference counting.
extern const char ort_multi_threaded asm("__libc_single_threaded") = 0;
#endif

#if defined(__GLIBCXX__) && _GLIBCXX_RELEASE < 11
// These two Itanium ABI names were added in GLIBCXX_3.4.29. The old
// libstdc++ already provides the exception and the equivalent shrink operation.
[[noreturn]] void ort_bad_array_length() asm("_ZSt28__throw_bad_array_new_lengthv");
void ort_bad_array_length() {
    throw std::bad_array_new_length();
}

void ort_string_reserve(std::string* s)
    asm("_ZNSt7__cxx1112basic_stringIcSt11char_traitsIcESaIcEE7reserveEv");
void ort_string_reserve(std::string* s) {
    s->shrink_to_fit();
}
#endif
#pragma GCC visibility pop
