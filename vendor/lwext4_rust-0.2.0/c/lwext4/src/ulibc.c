#include <string.h>
#include <stdint.h>
#include <limits.h>

#include "ext4_debug.h"

// +++++++++ musl +++++++++

#ifdef LWEXT4_ULIBC

#define ALIGN (sizeof(size_t))
#define ONES ((size_t) - 1 / UCHAR_MAX)
#define HIGHS (ONES * (UCHAR_MAX / 2 + 1))
#define HASZERO(x) (((x) - ONES) & ~(x) & HIGHS)

__attribute__((weak)) 
char *__stpcpy(char *restrict d, const char *restrict s)
{
#ifdef __GNUC__
        typedef size_t __attribute__((__may_alias__)) word;
        word *wd;
        const word *ws;
        if ((uintptr_t)s % ALIGN == (uintptr_t)d % ALIGN)
        {
                for (; (uintptr_t)s % ALIGN; s++, d++)
                        if (!(*d = *s))
                                return d;
                wd = (void *)d;
                ws = (const void *)s;
                for (; !HASZERO(*ws); *wd++ = *ws++)
                        ;
                d = (void *)wd;
                s = (const void *)ws;
        }
#endif
        for (; (*d = *s); s++, d++)
                ;

        return d;
}

__attribute__((weak)) 
char *strcpy(char *restrict dest, const char *restrict src)
{
        __stpcpy(dest, src);
        return dest;
}

__attribute__((weak)) 
int strcmp(const char *l, const char *r)
{
        for (; *l == *r && *l; l++, r++)
                ;
        return *(unsigned char *)l - *(unsigned char *)r;
}

__attribute__((weak)) 
int strncmp(const char *_l, const char *_r, size_t n)
{
        const unsigned char *l = (void *)_l, *r = (void *)_r;
        if (!n--)
                return 0;
        for (; *l && *r && n && *l == *r; l++, r++, n--)
                ;
        return *l - *r;
}

// fix me
__attribute__((weak)) 
FILE *const stdout = NULL;

__attribute__((weak)) 
int fflush(FILE *f)
{
        // printf("fflush() is not implemented !\n");
        return 0;
}

/*
 * This freestanding fallback can service page clears throughout the kernel.
 * Volatile accesses prevent the compiler from folding its loops into a call
 * back to memset. Word accesses only start at a properly aligned address.
 */
__attribute__((weak))
void *memset(void *s, int c, size_t n)
{
        typedef size_t __attribute__((__may_alias__)) fill_word;
        const unsigned char byte = (unsigned char)c;
        volatile unsigned char *p = s;

        while (n && (uintptr_t)p % sizeof(fill_word)) {
                *p++ = byte;
                --n;
        }
        if (!n)
                return s;
        volatile fill_word *words = (volatile fill_word *)p;
        const fill_word value = ONES * byte;
        while (n >= 8 * sizeof(fill_word)) {
                words[0] = value;
                words[1] = value;
                words[2] = value;
                words[3] = value;
                words[4] = value;
                words[5] = value;
                words[6] = value;
                words[7] = value;
                words += 8;
                n -= 8 * sizeof(fill_word);
        }
        while (n >= 4 * sizeof(fill_word)) {
                words[0] = value;
                words[1] = value;
                words[2] = value;
                words[3] = value;
                words += 4;
                n -= 4 * sizeof(fill_word);
        }
        while (n >= sizeof(fill_word)) {
                *words++ = value;
                n -= sizeof(fill_word);
        }
        p = (volatile unsigned char *)words;
        while (n) {
                *p++ = byte;
                --n;
        }
        return s;
}

// musl, typedef int (*cmpfun)(const void *, const void *);
typedef int (*__compar_fn_t)(const void *, const void *);
typedef int (*__compar_d_fn_t)(const void *, const void *, void *);
__attribute__((weak)) 
void qsort_r(void *base,
             size_t nel,
             size_t width,
             __compar_d_fn_t comp,
             void *arg)
{
        size_t wgap, i, j, k;
        char tmp;

        if ((nel > 1) && (width > 0))
        {
                // check for overflow
                // assert(nel <= ((size_t)(-1)) / width);
                ext4_assert(nel <= ((size_t)(-1)) / width);
                wgap = 0;
                do
                {
                        wgap = 3 * wgap + 1;
                } while (wgap < (nel - 1) / 3);
                /* From the above, we know that either wgap == 1 < nel or */
                /* ((wgap-1)/3 < (int) ((nel-1)/3) <= (nel-1)/3 ==> wgap <  nel. */
                wgap *= width; /* So this can not overflow if wnel doesn't. */
                nel *= width;  /* Convert nel to 'wnel' */
                do
                {
                        i = wgap;
                        do
                        {
                                j = i;
                                do
                                {
                                        register char *a;
                                        register char *b;

                                        j -= wgap;
                                        a = j + ((char *)base);
                                        b = a + wgap;
                                        if ((*comp)(a, b, arg) <= 0)
                                        {
                                                break;
                                        }
                                        k = width;
                                        do
                                        {
                                                tmp = *a;
                                                *a++ = *b;
                                                *b++ = tmp;
                                        } while (--k);
                                } while (j >= wgap);
                                i += width;
                        } while (i < nel);
                        wgap = (wgap - width) / 3;
                } while (wgap);
        }
}

__attribute__((weak)) 
void qsort(void *base,
           size_t nel,
           size_t width,
           __compar_fn_t comp)
{
        return qsort_r(base, nel, width, (__compar_d_fn_t)comp, NULL);
}

#endif
