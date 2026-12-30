#pragma once
#include <stdint.h>
#include <stddef.h>
#ifdef __wasm__
extern "C" double atan2(double, double);
extern "C" double fmod(double, double);
extern "C" void *memcpy(void *dst, const void *src, size_t n) {
    for (size_t i=0; i<n; ++i) ((uint8_t*)dst)[i] = ((const uint8_t*)src)[i];
    return dst;
}
extern "C" void *memset(void *dst, int v, size_t n) {
    for (size_t i=0; i<n; ++i) ((uint8_t*)dst)[i] = v;
    return dst;
}
#else
#include <math.h>
#include <string.h>
#endif

inline void require(bool ok) { if (!ok) __builtin_trap(); }
inline double lower(double a,double b) { return a<b ? a : b; }
inline double upper(double a,double b) { return a>b ? a : b; }
inline double signum(double x) { return (x>0)-(x<0); }
constexpr double pi = 3.141592653589793;

template<typename T,int N> struct Buffer {
    T data[N];
    static constexpr int length=N;
    T &operator[](int i) { require(unsigned(i)<N); return data[i]; }
    const T &operator[](int i) const { require(unsigned(i)<N); return data[i]; }
    T *begin() { return data; }
    T *end() { return data+N; }
    int indexOf(T value,int start) const {
        require(unsigned(start)<N);
        for(int i=start;i<N;++i) if(data[i]==value) return i;
        return -1;
    }
    int lastIndexOf(T value,int start) const {
        require(unsigned(start)<N);
        for(int i=start;i>=0;--i) if(data[i]==value) return i;
        return -1;
    }
};

template<typename T,int N> struct List {
    T data[N];
    int length;
    T &operator[](int i) { require(unsigned(i)<unsigned(length)); return data[i]; }
    T *begin() { return data; }
    T *end() { return data+length; }
    void push(const T &v) { require(length<N); data[length++]=v; }
    void splice(int i,int n) {
        require(n==1 && unsigned(i)<unsigned(length));
        --length;
        for (;i<length;++i) data[i]=data[i+1];
    }
    void shift() { splice(0,1); }
};
