cmake_minimum_required(VERSION 3.20)
project(platform_task_fixture LANGUAGES CXX)

find_package(r2kernel_cpp CONFIG REQUIRED)
add_executable(platform_task_fixture app.cpp)
target_compile_features(platform_task_fixture PRIVATE cxx_std_17)
target_link_libraries(platform_task_fixture PRIVATE r2kernel::cpp)
