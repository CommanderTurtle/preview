# frozen_string_literal: true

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
