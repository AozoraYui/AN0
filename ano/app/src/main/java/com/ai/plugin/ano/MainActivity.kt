package com.ai.plugin.ano

import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.viewModels
import com.ai.plugin.ano.ui.AnoApp
import com.ai.plugin.ano.ui.AnoViewModel

class MainActivity : ComponentActivity() {
    private val viewModel: AnoViewModel by viewModels()

    override fun onStart() {
        super.onStart()
        viewModel.onForeground()
    }

    override fun onStop() {
        viewModel.onBackground()
        super.onStop()
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        setContent {
            AnoApp(viewModel)
        }
    }
}
