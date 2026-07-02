/* -*- Mode: C++; tab-width: 8; indent-tabs-mode: nil; c-basic-offset: 2 -*-
 * vim: set ts=8 sts=2 et sw=2 tw=80:
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

#ifndef vm_Weval_h
#define vm_Weval_h

#ifdef ENABLE_JS_PBL_WEVAL

typedef void (*weval_func_t)();
struct weval_req_t;

namespace js {

struct Weval {
  weval_func_t func;
  weval_req_t* req;

 public:
  Weval();
  ~Weval();
};

}  // namespace js

#endif

#endif /* vm_Weval_h */
