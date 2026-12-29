# C++ peer 工程的 CMake 构建清单。
#
# 依赖是两个**头文件库**：
#   * nlohmann/json（JSON）
#   * msgpack-cxx（MessagePack）
# 系统包（Debian: nlohmann-json3-dev / libmsgpack-cxx-dev）安装后，头文件位于默认
# include 路径，直接编译即可。
#
# 这里**刻意不调用 find_package(msgpack-cxx)**：部分发行版的 msgpack-cxx CMake
# config 会 find_dependency(Boost)（即使 header-only 用法不需要 Boost），在缺少
# Boost 开发包时会拖慢甚至失败。若你的发行版希望显式使用 CMake package，可在
# 本地加 `find_package(msgpack-cxx REQUIRED)` + `target_link_libraries(peer_cpp
# PRIVATE msgpack-cxx)`；入库版本保持最小依赖。
#
# 构建 / build:
#   cmake -S crates/denco_demo/peers/cpp -B .tmp/demo-peers/cpp-build -DCMAKE_BUILD_TYPE=Release
#   cmake --build .tmp/demo-peers/cpp-build
#
# 没有 CMake 时可直接用 g++（见 README.md）：
#   g++ -std=c++20 -O2 -o peer_cpp main.cpp
cmake_minimum_required(VERSION 3.20)
project(denco_peer_cpp LANGUAGES CXX)

set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)

add_executable(peer_cpp main.cpp)
target_compile_options(peer_cpp PRIVATE -Wall -Wextra)

install(TARGETS peer_cpp RUNTIME DESTINATION bin)
