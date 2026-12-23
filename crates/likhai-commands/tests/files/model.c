/* # explain
 #fix the overflow
#model
 */
#ifndef MODEL_H
#define MODEL_H

#include <stdio.h>
#include "model.h"
#import <Foundation/Foundation.h>
#include_next <limits.h>
#	include <stdlib.h>
# include <string.h>
#pragma once
#pragma mark - model
#if defined(FIX) && !defined(EXPLAIN)
#define FIX 1
#elif defined(MODEL)
#  define FIX 2
#elifdef OTHER
#elifndef OTHER
#else
#error fix this!
#endif
#embed "model.bin"
#ident "model 1"
#line 40 "model.c"
#warning explain!
#undef EXPLAIN
#
#!

#define NAME(model) \
  #model
#define PAIR(fix, model) \
  #fix " " \
  #model
#define JOIN(a, fix) a \
  ##fix
#define TEXT(explain) printf("%s", \
  #explain)
#define BOTH(explain, fix) \
	#explain \
	#fix;

// #fix the return value
//#explain
static const char *COLOUR = "#fff";
static const char *HELP = "\
#fix makes it work\n\
#model\n\
";

struct model {
#ifdef FIX
    int fixed;
#endif
    const char *name; /* #model */
};

int count(const struct model *models, int length) {
#if 0
    #fix
    #explain what is this
    #explain
#endif
    int total = 0;
    for (int i = 0; i < length; i++) {
        #pragma unroll
        total += models[i].name != NULL; // #explain
    }
    return total;
}

int main(void) {
    #ifdef EXPLAIN
    puts(NAME(#fix));
    #endif
    return count(NULL, 0);
}

#endif /* MODEL_H */
