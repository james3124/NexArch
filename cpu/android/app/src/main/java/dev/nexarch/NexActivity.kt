package dev.nexarch

import android.app.Activity
import android.os.Bundle
import android.view.View
import android.view.ViewGroup
import android.view.WindowManager
import android.widget.AdapterView
import android.widget.ArrayAdapter
import android.widget.Button
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.Spinner
import android.widget.TextView

/**
 * Game-management shell for NexArch.
 *
 * The list is populated from the compatibility database assets; selecting a
 * game sets its performance profile, and launching it reveals the SurfaceView
 * that owns the native session. The UI itself never renders.
 */
class NexActivity : Activity() {

    private lateinit var view: NexView
    private lateinit var menu: LinearLayout
    private lateinit var profileSpinner: Spinner

    private data class Game(val label: String, val profile: Int)

    private val games = listOf(
        Game("Retro 2D (x86, D3D9)", 0),
        Game("Indie D3D11 (x86-64)", 1),
        Game("Old D3D9 game (x86)", 0),
        Game("Tiny Win32 app (x86)", 2),
    )

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)

        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)

        view = NexView(this)
        menu = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setBackgroundColor(0xFF101418.toInt())
            val pad = 24
            setPadding(pad, pad, pad, pad)
        }

        menu.addView(TextView(this).apply {
            text = "NexArch — Windows games on ARM64"
            textSize = 20f
            setTextColor(0xFFE8EEF5.toInt())
        })

        val gameList = Spinner(this).apply {
            adapter = ArrayAdapter(
                this@NexActivity,
                android.R.layout.simple_spinner_dropdown_item,
                games.map { it.label },
            )
        }
        menu.addView(gameList)

        profileSpinner = Spinner(this).apply {
            adapter = ArrayAdapter(
                this@NexActivity,
                android.R.layout.simple_spinner_dropdown_item,
                listOf("Low — 20k steps/frame", "Medium — 60k steps/frame", "High — 120k steps/frame"),
            )
            setSelection(1)
        }
        menu.addView(profileSpinner)

        gameList.onItemSelectedListener = object : AdapterView.OnItemSelectedListener {
            override fun onItemSelected(parent: AdapterView<*>, v: View?, pos: Int, id: Long) {
                profileSpinner.setSelection(games[pos].profile)
            }
            override fun onNothingSelected(parent: AdapterView<*>) {}
        }

        menu.addView(Button(this).apply {
            text = "Launch"
            setOnClickListener { launch() }
        })
        menu.addView(TextView(this).apply {
            text = "Touch controls are forwarded to the guest input layer. " +
                "Graphics are rasterized on the CPU; no GPU backend is used."
            textSize = 13f
            setTextColor(0xFF9FB0C0.toInt())
        })

        val root = FrameLayout(this)
        root.addView(view, ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT)
        root.addView(menu, ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT)
        setContentView(root)
    }

    private fun launch() {
        menu.visibility = View.GONE
        view.setProfile(profileSpinner.selectedItemPosition)
        view.onResumed()
    }

    override fun onResume() {
        super.onResume()
        if (menu.visibility == View.GONE) view.onResumed()
    }

    override fun onPause() {
        view.onPaused()
        super.onPause()
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (hasFocus) {
            window.decorView.systemUiVisibility =
                View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY or
                    View.SYSTEM_UI_FLAG_FULLSCREEN or
                    View.SYSTEM_UI_FLAG_HIDE_NAVIGATION
        }
    }
}
