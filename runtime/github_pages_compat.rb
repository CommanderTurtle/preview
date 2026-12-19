# frozen_string_literal: true

# Ruby 3.0 removed the taint API. github-pages pins liquid 4.0.3, which still
# calls obj.tainted? from Liquid::Variable#taint_check and String#untaint from
# the escape filter, so a Pages bundle on a newer interpreter dies on the first
# rendered variable. Taint stopped doing anything in Ruby 2.7; restore that
# no-op answer here and leave the installed gem untouched.
unless Object.method_defined?(:tainted?)
  class Object
    def tainted?
      false
    end

    def untaint
      self
    end
  end
end

# Ruby 3.0 stopped turning a trailing Hash back into keyword arguments.
# pathutil 0.16.2 collects **kwd and then passes that hash to File.read as a
# positional argument, so jekyll 3.9's /proc/version probe
# (Jekyll::Utils::Platforms#proc_version, reached from --watch on Linux) aborts
# with "no implicit conversion of Hash into Integer" before the server binds.
# Re-dispatch the hash the way the gem was written; the answer is unchanged.
if Gem::Version.new(RUBY_VERSION) >= Gem::Version.new("3.0")
  require "pathutil"

  class Pathutil
    def read(*args, **kwd)
      kwd[:encoding] ||= encoding
      text = File.read(self, *args, **kwd)
      normalize[:read] ? text.encode(universal_newline: true) : text
    end
  end
end

# github-pages 232 pins jekyll-github-metadata 2.16.1. On Ruby 3.4,
# Backtrace::Location#label is qualified (for example,
# "Jekyll::GitHubMetadata::EditLinkTag#parts"), which is not a legal Ruby
# instance-variable name. base_label preserves the method name expected by the
# plugin's memoizer. Keep the patch local to the preview process and leave the
# installed gem untouched.
if Gem::Version.new(RUBY_VERSION) >= Gem::Version.new("3.4")
  require "jekyll-github-metadata"

  class Jekyll::GitHubMetadata::EditLinkTag
    private

    def memoize_conditionally
      return yield if renderer_cached?

      dispatcher = :"@#{caller_locations(1, 1).first.base_label}"
      if instance_variable_defined?(dispatcher)
        instance_variable_get(dispatcher)
      else
        instance_variable_set(dispatcher, yield)
      end
    end
  end
end
