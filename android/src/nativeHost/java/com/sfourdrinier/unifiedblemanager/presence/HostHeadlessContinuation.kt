package com.sfourdrinier.unifiedblemanager.presence

import android.content.Context

@Suppress("UNUSED_PARAMETER")
internal fun dispatchHostHeadlessContinuation(
  context: Context,
  peer: String,
  declaration: BackgroundContinuationDeclaration,
): ContinuationOutcome = ContinuationOutcome.failed(
  ContinuationStrategy.HEADLESS_TASK,
  "capability.unsupported",
  "This Android host does not provide a React Native headless task runtime",
  null,
)
