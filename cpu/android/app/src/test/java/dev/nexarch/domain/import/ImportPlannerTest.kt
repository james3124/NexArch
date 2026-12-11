package dev.nexarch.domain.import

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import java.io.File

class ImportPlannerTest {

    @get:Rule
    val tmp = TemporaryFolder()

    @Test
    fun `ranks root exe first and demotes helpers`() {
        val root = tmp.newFolder("MyGame")
        File(root, "setup.exe").writeBytes(PeInspectorTest.minimalPe(0x8664, 2))
        File(root, "MyGame.exe").writeBytes(
            PeInspectorTest.minimalPe(
                0x8664, 2,
                versionStrings = mapOf("ProductName" to "My Game"),
            ),
        )
        File(root, "redist").mkdirs()
        File(root, "redist/vcredist.exe").writeBytes(PeInspectorTest.minimalPe(0x8664, 2))

        val plan = ImportPlanner.planFolder(root)

        assertEquals("MyGame.exe", plan.suggestedExeRel)
        assertEquals("My Game", plan.suggestedTitle)
        assertTrue(plan.candidates.size >= 3)
        assertTrue(ImportProblem.MultipleExecutables::class.java.isInstance(
            plan.problems.firstOrNull { it is ImportProblem.MultipleExecutables },
        ))
        assertNotNull(plan.candidates.first().pe)
    }

    @Test
    fun `no executable is a problem not a crash`() {
        val root = tmp.newFolder("empty")
        File(root, "readme.txt").writeText("hello")
        val plan = ImportPlanner.planFolder(root)
        assertTrue(ImportProblem.NoExecutable in plan.problems)
        assertEquals(null, plan.suggestedExeRel)
    }

    @Test
    fun `missing folder is source unreachable`() {
        val plan = ImportPlanner.planFolder(File(tmp.root, "does-not-exist"))
        assertTrue(ImportProblem.SourceUnreachable in plan.problems)
    }
}
