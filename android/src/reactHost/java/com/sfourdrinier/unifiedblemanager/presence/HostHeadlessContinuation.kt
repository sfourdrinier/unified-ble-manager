package com.sfourdrinier.unifiedblemanager.presence

import android.content.Context

internal fun dispatchHostHeadlessContinuation(
  context: Context,
  peer: String,
  declaration: BackgroundContinuationDeclaration,
): ContinuationOutcome = UbmHeadlessContinuationService.dispatch(context, peer, declaration)
