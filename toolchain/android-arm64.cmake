include_guard(GLOBAL)
set(ANDROID_ABI arm64-v8a)
set(ANDROID_PLATFORM android-30)
set(ANDROID_STL c++_static)
set(ANDROID_SUPPORT_FLEXIBLE_PAGE_SIZES ON)
include("$ENV{ANDROID_NDK_HOME}/build/cmake/android.toolchain.cmake")

foreach(lang C CXX ASM)
    string(APPEND CMAKE_${lang}_FLAGS
        " -ffile-prefix-map=\"$ENV{HOME}=/build\""
        " -ffile-prefix-map=\"$ENV{SOURCE_ROOT}=/src\""
        " -ffile-prefix-map=\"$ENV{ANDROID_NDK_HOME}=/ndk\"")
endforeach()
